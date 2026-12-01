//! Moods: the eyes each one draws and its beat range.

use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum BotMood {
    #[default]
    Idle,
    Watching,
    Listening,
    Thinking,
    Happy,
    Dizzy,
    Wink,
    Sleepy,
}

impl BotMood {
    /// Left and right eye.
    pub(super) fn eyes(self) -> [Eye; 2] {
        match self {
            Self::Idle | Self::Watching | Self::Thinking => [Eye::Oval; 2],
            Self::Listening => [Eye::Round; 2],
            Self::Happy => [Eye::Up; 2],
            Self::Dizzy => [Eye::Cross; 2],
            Self::Wink => [Eye::Oval, Eye::Up],
            Self::Sleepy => [Eye::Down; 2],
        }
    }

    /// Seconds between pose changes (BotFace.swift `beat`).
    pub(super) fn beat(self) -> Range<f32> {
        match self {
            Self::Dizzy => 0.18..0.24,
            Self::Listening | Self::Happy | Self::Wink => 0.45..0.6,
            Self::Sleepy => 2.5..3.5,
            Self::Idle | Self::Watching | Self::Thinking => 1.2..2.6,
        }
    }

    pub(super) fn blinks(self) -> bool {
        matches!(self, Self::Idle | Self::Watching)
    }
}

/// One drawn eye: a tall oval at rest, round when listening, an arc up or down, a
/// cross, or the oval shut for a blink.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Eye {
    Oval,
    Round,
    Up,
    Down,
    Cross,
    Shut,
}

impl Eye {
    /// The eye's number in the renderer; a shut eye is the oval, squashed by the blink.
    pub(super) fn drawing(self) -> f32 {
        match self {
            Self::Oval | Self::Shut => 0.,
            Self::Round => 1.,
            Self::Up => 2.,
            Self::Down => 3.,
            Self::Cross => 4.,
        }
    }
}
