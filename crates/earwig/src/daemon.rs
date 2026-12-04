//! Daemon wiring, the thin socket clients, `earwig transcribe` and `earwig devices`.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use earwig_core::audio::{self, Source};
use earwig_core::config::{ConfigStore, InsertConfig};
use earwig_core::controller::{self, Handle, Parts};
use earwig_core::engine::{Backend, EngineFactory, EngineOptions};
use earwig_core::events::{Command, Event, InsertMethod};
use earwig_core::insert::{self, InsertError, Inserter};
use earwig_core::models::ModelManager;
use earwig_core::{SAMPLE_RATE, desktop, hotkey, ipc, paths, permissions};
use earwig_transcribe::TranscribeEngine;

/// Raise the running daemon's settings, or start the daemon with them open (desktop entry).
pub fn settings() -> anyhow::Result<()> {
    if ipc::request(&Command::ShowSettings).is_ok() {
        return Ok(());
    }
    run(false, true)
}

pub fn run(headless: bool, open_settings: bool) -> anyhow::Result<()> {
    // Bind first so a second instance stops before touching mic or GPU.
    let server = ipc::Server::bind(&paths::socket())?;
    let socket = server.path().to_owned();
    let config = ConfigStore::load()?;
    if let Some(e) = config.user_error() {
        log::error!("settings file ignored, using defaults: {e}");
    }
    let settings = config.config().clone();
    let models = Arc::new(ModelManager::new(paths::models_dir()));
    let engine: Arc<dyn EngineFactory> = Arc::new(TranscribeEngine::new());
    let caps = desktop::probe();
    let insert_caps = caps.clone();
    let inserter = Box::new(move |config: &InsertConfig| -> Box<dyn Inserter> {
        insert::auto(config, &insert_caps).unwrap_or_else(|e| {
            log::warn!("no way to insert text in this session ({e:#}); dictations are lost");
            Box::new(Unavailable(format!("{e:#}")))
        })
    });
    let sources = hotkey::sources(&settings.hotkey, &caps);
    let mut hotkey_sources = vec!["socket".to_owned()];
    hotkey_sources.extend(sources.iter().map(|s| s.name().to_owned()));
    // Test machines without a mic (Windows CI) make every dictation hear a recording instead.
    let source = match std::env::var_os("EARWIG_AUDIO_FILE") {
        Some(path) => {
            let path = PathBuf::from(path);
            log::warn!(
                "EARWIG_AUDIO_FILE: dictations hear {} instead of the microphone",
                path.display()
            );
            Source::Clip(audio::read_wav(&path)?.into())
        }
        None => Source::Microphone,
    };

    let handle = controller::spawn_with_source(
        Parts {
            config,
            models,
            engine,
            inserter,
            hotkey_sources,
            updates: earwig_core::update::Updates::detect(),
        },
        source,
    )?;
    for source in sources {
        let commands = handle.commands();
        let name = source.name();
        thread::Builder::new()
            .name(format!("earwig-hotkey-{name}"))
            .spawn(move || {
                if let Err(e) = source.run(commands) {
                    log::warn!("hotkey source {name} stopped: {e:#}");
                }
            })?;
    }
    server.serve(handle.clone())?;
    log::info!("listening on {}", socket.display());

    // macOS asks for missing permissions once per build; settings opens until they're granted.
    let missing = permissions::ask_once(&paths::state_dir());
    for permission in &missing {
        log::warn!("{}", permissions::missing_message(*permission));
    }
    if !headless {
        crate::ui::run(
            handle.clone(),
            caps,
            open_settings || !missing.is_empty(),
            socket.clone(),
        );
    }
    // Return only once the model is freed: GPU backends crash at exit with one alive.
    let events = handle.subscribe();
    if !headless {
        handle.send(Command::Quit);
    }
    while events.recv().is_ok() {}
    finish(&handle, &socket, headless);
    Ok(())
}

/// What the daemon does once the controller is gone (the model freed): the
/// socket file goes, and an app an update put in place (macOS) starts. Also
/// called by the UI before it quits, as on macOS quitting ends the process
/// at once. A second call does nothing.
pub fn finish(handle: &Handle, socket: &Path, headless: bool) {
    // Windows pipes go away by themselves; a Unix socket file stays behind.
    // Gone before the new app starts, which would take it for this daemon's.
    #[cfg(unix)]
    let _ = std::fs::remove_file(socket);
    #[cfg(not(unix))]
    let _ = socket;
    // Only an update sets it: a plain Quit starts nothing.
    if let Some(app) = handle.take_relaunch() {
        #[cfg(target_os = "macos")]
        earwig_core::update::relaunch(&app, headless);
        #[cfg(not(target_os = "macos"))]
        let _ = (app, headless);
    }
}

/// Stand-in when nothing can insert text here: every dictation fails.
struct Unavailable(String);

impl Inserter for Unavailable {
    fn methods(&self) -> Vec<InsertMethod> {
        Vec::new()
    }

    fn insert(&mut self, _text: &str) -> Result<InsertMethod, InsertError> {
        Err(InsertError::Failed(anyhow::anyhow!(
            "no insertion backend: {}",
            self.0
        )))
    }

    fn copy_to_clipboard(&mut self, _text: &str) -> Result<(), InsertError> {
        Err(InsertError::NotApplicable(self.0.clone()))
    }
}

pub fn send(cmd: &Command) -> anyhow::Result<()> {
    ipc::request(cmd)?;
    Ok(())
}

pub fn status() -> anyhow::Result<()> {
    match ipc::request(&Command::Status)? {
        Some(Event::Status { status }) => {
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        other => anyhow::bail!("unexpected reply: {other:?}"),
    }
}

pub fn events() -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    for event in ipc::subscribe()? {
        let line = serde_json::to_string(&event?)?;
        match writeln!(out, "{line}").and_then(|()| out.flush()) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            other => other?,
        }
    }
    Ok(())
}

/// Feeds WAVs in 100 ms chunks like live audio, as fast as the model takes them.
pub fn transcribe_files(wavs: &[PathBuf], backend: Option<&str>) -> anyhow::Result<()> {
    let config = ConfigStore::load()?;
    let settings = config.config();
    let models = ModelManager::new(paths::models_dir());
    let spec = crate::configured_model(&models, &settings.model);
    let path = models.resolve(&spec)?;
    let backend = match backend {
        Some("cpu") => Backend::Cpu,
        Some("gpu") => Backend::Gpu,
        Some(_) => Backend::Auto,
        None => settings.model.backend,
    };
    let options = EngineOptions {
        backend,
        language: settings.model.language.clone(),
    };
    let started = Instant::now();
    let mut model = TranscribeEngine::new().load(&path, &options)?;
    let info = model.info().clone();
    eprintln!(
        "{spec}: {} on {}, {}, loaded in {} ms",
        info.architecture,
        info.backend,
        if info.streaming {
            "streaming"
        } else {
            "re-decoding"
        },
        started.elapsed().as_millis()
    );
    for wav in wavs {
        transcribe_one(model.as_mut(), wav)?;
    }
    Ok(())
}

fn transcribe_one(model: &mut dyn earwig_core::engine::Model, wav: &Path) -> anyhow::Result<()> {
    let pcm = audio::read_wav(wav)?;
    let audio_ms = pcm.len() * 1000 / SAMPLE_RATE as usize;
    let started = Instant::now();
    model.begin()?;
    let mut updates = 0;
    for chunk in pcm.chunks(SAMPLE_RATE as usize / 10) {
        if model.feed(chunk)?.is_some() {
            updates += 1;
        }
    }
    let fed = started.elapsed();
    let finishing = Instant::now();
    let text = model.finish()?;
    let finish = finishing.elapsed();
    println!("{text}");
    #[allow(clippy::cast_precision_loss)]
    let rtf = started.elapsed().as_secs_f64() / (audio_ms as f64 / 1000.0);
    eprintln!(
        "{}: {audio_ms} ms of audio; fed in {} ms with {updates} live updates; \
         final text {} ms after the last sample; real-time factor {rtf:.3}",
        wav.display(),
        fed.as_millis(),
        finish.as_millis(),
    );
    Ok(())
}

/// One line per mic: the id `[audio] device` takes, then its display name if different.
pub fn devices() -> anyhow::Result<()> {
    let found = audio::input_devices(None)?;
    let width = found
        .devices
        .iter()
        .map(|device| device.id.chars().count())
        .max()
        .unwrap_or(0);
    for device in &found.devices {
        let mark = if found.default.as_ref() == Some(device) {
            "  (default)"
        } else {
            ""
        };
        if device.name == device.id {
            println!("{}{mark}", device.id);
        } else {
            println!("{:width$}  {}{mark}", device.id, device.name);
        }
    }
    Ok(())
}
