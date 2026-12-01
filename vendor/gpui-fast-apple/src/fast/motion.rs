use crate::metal_renderer::InstanceBinding;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLRenderCommandEncoder;

/// Slot 27 precedes the rounded clip bindings at 28 and 29.
pub(crate) fn bind(
    command_encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    motions: &InstanceBinding,
) {
    // SAFETY: The motion table was written by `write_instances` for this frame and is
    // read-only; Metal retains the buffer until the frame completes.
    unsafe {
        command_encoder.setVertexBuffer_offset_atIndex(Some(&motions.buffer), motions.offset, 27);
        command_encoder.setFragmentBuffer_offset_atIndex(Some(&motions.buffer), motions.offset, 27);
    }
}

// Guard the C/Metal ABI mirrored in `src/fast/release_gpui/src/scene.rs`.
const _: () = {
    use gpui::{Hsla, MotionTransform, TransformationMatrix};
    use std::mem::{align_of, offset_of, size_of};

    assert!(size_of::<TransformationMatrix>() == 24);
    assert!(size_of::<Hsla>() == 16);
    assert!(size_of::<MotionTransform>() == 72);
    assert!(align_of::<MotionTransform>() == 4);
    assert!(offset_of!(MotionTransform, transformation) == 0);
    assert!(offset_of!(MotionTransform, opacity) == 24);
    assert!(offset_of!(MotionTransform, highlight_center) == 28);
    assert!(offset_of!(MotionTransform, highlight_radius) == 32);
    assert!(offset_of!(MotionTransform, highlight_layers) == 36);
    assert!(offset_of!(MotionTransform, highlight_color) == 40);
    assert!(offset_of!(MotionTransform, reveal_edge) == 56);
    assert!(offset_of!(MotionTransform, reveal_feather) == 60);
    assert!(offset_of!(MotionTransform, custom) == 64);
};
