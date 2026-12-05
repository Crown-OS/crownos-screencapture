mod input;

use std::path::Path;

use crownos_config::schema::VideoCodec;
use ffmpeg_next::{Dictionary, encoder, format, frame, picture};

use self::input::NvencInput;
use super::hardware::HardwareContext;
use super::vulkan::vulkan_device;
use super::{Crop, VideoBackend, VideoEncoder, VideoSettings, drain, flush, open_encoder};
use crate::capture::{BufferKind, CapturedFrame, FramePixels};
use crate::record::{EncodedStream, PacketSink, RecordError};

/// Hardware encoding through NVENC, for NVIDIA cards whose proprietary driver has no VA-API
/// encoder. The compositor's dmabufs cross onto the GPU through Vulkan and then into CUDA,
/// so no frame is ever copied through the CPU.
#[derive(Debug, Default, Clone, Copy)]
pub struct NvencBackend;

impl VideoBackend for NvencBackend {
    fn name(&self) -> &'static str {
        "NVENC"
    }

    fn buffer_kind(&self) -> BufferKind {
        BufferKind::Gpu
    }

    fn open(
        &self,
        first: &CapturedFrame,
        render_node: Option<&Path>,
        settings: &VideoSettings,
    ) -> Result<Box<dyn VideoEncoder>, RecordError> {
        let FramePixels::Gpu(dmabuf) = &first.pixels else {
            return Err(RecordError::WrongBuffer);
        };
        let drm = HardwareContext::device(
            ffmpeg_next::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
            render_node,
        )?;
        let vulkan = vulkan_device(&drm)?;
        let mut input = NvencInput::new(&drm, &vulkan, dmabuf, settings.crop)?;
        let frames = input.filters.output_frames()?;
        let output = settings.crop.within(dmabuf.width, dmabuf.height);
        let encoder = open_encoder(
            encoder_name(settings.codec),
            format::Pixel::CUDA,
            output.width,
            output.height,
            settings,
            // SAFETY: the encoder context takes ownership of the new reference.
            |video| unsafe { (*video.as_mut_ptr()).hw_frames_ctx = frames.new_reference() },
            Dictionary::new(),
        )?;
        Ok(Box::new(NvencEncoder {
            drm_device: drm,
            vulkan_device: vulkan,
            input,
            encoder,
            crop: settings.crop,
            converted: frame::Video::empty(),
        }))
    }
}

fn encoder_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264_nvenc",
        VideoCodec::Hevc => "hevc_nvenc",
        VideoCodec::Av1 => "av1_nvenc",
    }
}

struct NvencEncoder {
    drm_device: HardwareContext,
    vulkan_device: HardwareContext,
    input: NvencInput,
    encoder: encoder::Video,
    crop: Crop,
    converted: frame::Video,
}

// SAFETY: every FFmpeg object here is owned by the encoder, which is opened on the capture
// thread and then moved to the encode thread, so one thread at a time uses it. The cached
// mappings hold their own imports of the GPU memory, never a frame handle.
unsafe impl Send for NvencEncoder {}

impl EncodedStream for NvencEncoder {
    fn context(&self) -> &ffmpeg_next::codec::Context {
        &self.encoder
    }
}

impl VideoEncoder for NvencEncoder {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        timestamp: i64,
        picture: picture::Type,
        sink: &mut dyn PacketSink,
    ) -> Result<(), RecordError> {
        let FramePixels::Gpu(dmabuf) = &frame.pixels else {
            return Err(RecordError::WrongBuffer);
        };
        if !self.input.accepts(dmabuf) {
            self.input = NvencInput::new(
                &self.drm_device,
                &self.vulkan_device,
                dmabuf,
                self.crop,
            )?;
        }
        self.input.push(frame, dmabuf, timestamp, picture)?;
        while self.input.filters.pull(&mut self.converted)? {
            self.encoder.send_frame(&self.converted)?;
            drain(&mut self.encoder, sink)?;
        }
        Ok(())
    }

    fn finish(&mut self, sink: &mut dyn PacketSink) -> Result<(), RecordError> {
        flush(&mut self.encoder, sink)
    }
}
