use ffmpeg_next::ffi::{AV_HWFRAME_MAP_READ, AVPixelFormat};
use ffmpeg_next::{frame, picture};

use super::super::Crop;
use super::super::dmabuf::{map_frame, software_format, wait_for_writer};
use super::super::filter::FilterChain;
use super::super::hardware::HardwareContext;
use super::super::slots::SlotCache;
use crate::capture::{CapturedFrame, DmabufFrame, PixelFormat, PixelRect};
use crate::record::RecordError;

const MAP_FLAGS: i32 = AV_HWFRAME_MAP_READ as i32;

/// The conversion graph for one input size and format, with each ring slot mapped into Vulkan
/// and from there, without a copy, into CUDA for NVENC.
pub struct NvencInput {
    width: u32,
    height: u32,
    fourcc: u32,
    crop: PixelRect,
    drm_frames: HardwareContext,
    vulkan_frames: HardwareContext,
    images: SlotCache<frame::Video>,
    pub filters: FilterChain,
}

impl NvencInput {
    pub fn new(
        drm_device: &HardwareContext,
        vulkan_device: &HardwareContext,
        frame: &DmabufFrame,
        crop: Crop,
    ) -> Result<Self, RecordError> {
        let format = PixelFormat::from_drm_fourcc(frame.fourcc).ok_or(RecordError::WrongBuffer)?;
        let output = crop.within(frame.width, frame.height);
        let drm_frames = drm_device.frames(
            AVPixelFormat::AV_PIX_FMT_DRM_PRIME,
            software_format(format),
            frame.width,
            frame.height,
        )?;
        let vulkan_frames =
            drm_frames.derive_frames(AVPixelFormat::AV_PIX_FMT_VULKAN, vulkan_device, MAP_FLAGS)?;
        // The Vulkan frames map onto the CUDA device `hwmap` derives from the same GPU, and
        // `scale_cuda` converts to the NV12 NVENC wants.
        let filters = FilterChain::new(
            AVPixelFormat::AV_PIX_FMT_VULKAN,
            frame.width,
            frame.height,
            Some(&vulkan_frames),
            &format!(
                "hwmap=derive_device=cuda:mode=direct,\
                 scale_cuda=w={}:h={}:format=nv12",
                output.width, output.height
            ),
            0,
        )?;
        Ok(Self {
            width: frame.width,
            height: frame.height,
            fourcc: frame.fourcc,
            crop: output,
            drm_frames,
            vulkan_frames,
            images: SlotCache::new(),
            filters,
        })
    }

    pub fn accepts(&self, frame: &DmabufFrame) -> bool {
        (self.width, self.height, self.fourcc) == (frame.width, frame.height, frame.fourcc)
    }

    /// Feeds the mapped image of `captured`'s slot into the graph, stamped `timestamp` and
    /// marked as a `picture`.
    pub fn push(
        &mut self,
        captured: &CapturedFrame,
        dmabuf: &DmabufFrame,
        timestamp: i64,
        picture: picture::Type,
    ) -> Result<(), RecordError> {
        wait_for_writer(dmabuf)?;
        let image = self
            .images
            .get_or_try_insert(captured.slot, captured.generation, || {
                map_frame(
                    dmabuf,
                    &self.drm_frames,
                    &self.vulkan_frames,
                    AVPixelFormat::AV_PIX_FMT_VULKAN,
                    MAP_FLAGS,
                    self.crop,
                )
            })?;
        image.set_pts(Some(timestamp));
        image.set_kind(picture);
        let pushed = self.filters.push_reference(image);
        image.set_kind(picture::Type::None);
        pushed
    }
}
