use std::time::{Duration, Instant};

use crate::Event;
use crate::hotkey::Hotkey;
use crate::key::{Held, Key};
use crate::matcher::{Action, Edge, Mask, Withheld};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hold {
    pub hotkey: Hotkey,
    pub after: Duration,
    // same trigger w/ more modifiers: adding em mid hold throws the dictation away
    pub discard: Option<Hotkey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    // down, but could still turn out to be a tap
    Pending(Instant),
    Held,
}

// we can't know if a press is a tap or a hold until it's over, so:
//
//   down ......... up          tap: down goes out right before the up
//   down .. other key          just typing fast: down goes out before the other key
//   down ............. after   hold: the down never goes out
//
// modifiers alone never get withheld, nothing happens if you press em for nothing
#[derive(Debug)]
pub(crate) struct Holder {
    hold: Hold,
    stage: Stage,
}

impl Holder {
    pub(crate) fn new(hold: Hold) -> Self {
        Self {
            hold,
            stage: Stage::Idle,
        }
    }

    pub(crate) fn hold(&self) -> &Hold {
        &self.hold
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.stage == Stage::Idle
    }

    pub(crate) fn is_held(&self) -> bool {
        self.stage == Stage::Held
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        match self.stage {
            Stage::Pending(since) => Some(since + self.hold.after),
            _ => None,
        }
    }

    pub(crate) fn forget_pending(&mut self) {
        if matches!(self.stage, Stage::Pending(_)) {
            self.stage = Stage::Idle;
        }
    }

    pub(crate) fn fire(&mut self) -> Action {
        if !matches!(self.stage, Stage::Pending(_)) {
            return Action::default();
        }
        self.stage = Stage::Held;
        let hotkey = &self.hold.hotkey;
        Action {
            event: Some(Event::Held),
            mask: if hotkey.needs_mask() && !hotkey.is_modifier_only() {
                Mask::After
            } else {
                Mask::None
            },
            ..Action::default()
        }
    }

    pub(crate) fn edge(&mut self, key: Option<Key>, edge: Edge, held: Held) -> Action {
        let hotkey = &self.hold.hotkey;
        let alone = hotkey.is_modifier_only();
        let trigger = key.is_some_and(|key| hotkey.is_trigger(key));
        let modifier = key.is_some_and(|key| key.modifier().is_some());
        let swallow = Action {
            swallow: !alone,
            ..Action::default()
        };
        let let_go = Action {
            withheld: if alone { Withheld::No } else { Withheld::Send },
            ..Action::default()
        };
        match (self.stage, edge, trigger) {
            (Stage::Idle, Edge::Down, true) if hotkey.modifiers_match(held) => {
                self.stage = Stage::Pending(Instant::now());
                Action {
                    withheld: if alone { Withheld::No } else { Withheld::Keep },
                    ..swallow
                }
            }
            (Stage::Pending(_), Edge::Up, true) | (Stage::Pending(_), Edge::Down, false) => {
                self.stage = Stage::Idle;
                let_go
            }
            (Stage::Pending(_), Edge::Up, false) if modifier => {
                self.stage = Stage::Idle;
                let_go
            }
            (Stage::Pending(_) | Stage::Held, Edge::Down | Edge::Repeat, true) => swallow,
            (Stage::Held, Edge::Up, true) => {
                self.stage = Stage::Idle;
                let mask = alone && hotkey.needs_mask();
                Action {
                    event: Some(Event::Released),
                    swallow: !alone || mask,
                    mask: if mask { Mask::Release } else { Mask::None },
                    ..Action::default()
                }
            }
            (Stage::Held, Edge::Down, false) if alone => {
                self.stage = Stage::Idle;
                Action {
                    event: Some(Event::Chord),
                    ..Action::default()
                }
            }
            (Stage::Held, Edge::Down, false) if modifier && self.discards(held, key) => Action {
                event: Some(Event::Discard),
                ..Action::default()
            },
            _ => Action::default(),
        }
    }

    fn discards(&self, held: Held, added: Option<Key>) -> bool {
        let held = added.map_or(held, |key| held.with(key));
        self.hold.discard.as_ref().is_some_and(|discard| {
            discard.trigger() == self.hold.hotkey.trigger() && discard.modifiers_match(held)
        })
    }
}
