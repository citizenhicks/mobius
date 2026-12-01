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
