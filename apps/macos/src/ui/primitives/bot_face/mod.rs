//! SwiftUI's BotFace: a tinted solid lit per pixel, whose two eyes carry the Bot's mood.
//!
//! `BotFace` is the static face for lists and rows. `lively_face` returns a
//! `BotFaceView` entity for hero and header faces: it animates only while it is
//! rendered. Glides between poses and drifting z's are GPU motions, so the window
//! renders again only when a beat picks a new pose, a blink starts or ends, the mood
//! changes, or a drag turns the face by hand.
//!
//! A face is one quad filled with `gpui::blob`: the Metal quad shader marches the
//! shape, lights it and draws the eyes on its surface, so a gaze turns the whole body
//! and the eyes follow its curve. There are no brows, blush or glints. Faces of
//! `DETAIL` size also stand on a ground shadow that shrinks as the head lifts, sleep
//! with drifting z's, turn under a drag and spin once on a click.

mod draw;
#[cfg(feature = "snapshot")]
mod glide_parity;
mod mood;
mod pose;
mod view;

pub(crate) use draw::{BotFace, shape_label};
#[cfg(feature = "snapshot")]
pub(crate) use glide_parity::glide_parity;
pub(crate) use mood::BotMood;
pub(crate) use view::{BotFaceView, lively_face};
