use std::{ffi::CStr, mem, ptr};

use ash::{Device, Entry, Instance, vk};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    core::{ColorRange, ColorSpace, ColorTransfer, DEFAULT_HDR_SOURCE_PEAK_NITS},
    decoder::VideoPlane,
    error::{EngineError, Result},
    renderer::RenderFrame,
};

pub use super::convert::{ScalingMode, ToneMappingMode};

const FRAMES_IN_FLIGHT: usize = 2;

const PRESENT_VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present_vert.spv"));
const PRESENT_FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present_frag.spv"));

/// Size of the shader push-constant block. Keep in sync with `present.wgsl`.
/// Eight 16-byte rows: 128 bytes, the guaranteed push-constant minimum.
const PRESENT_PARAMS_SIZE: u32 = mem::size_of::<PresentParams>() as u32;

#[derive(Debug, Clone, Copy)]
pub struct VulkanPresentConfig {
    pub vsync: bool,
    pub clear_color: [u8; 4],
    pub scaling: ScalingMode,
    /// HDR to SDR treatment for HDR10/HLG frames during GPU shading.
    pub tone_mapping: ToneMappingMode,
}

impl Default for VulkanPresentConfig {
    fn default() -> Self {
        Self {
            vsync: true,
            clear_color: [0, 0, 0, 255],
            scaling: ScalingMode::default(),
            tone_mapping: ToneMappingMode::default(),
        }
    }
}

struct SwapchainResources {
    swapchain: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
    /// `true` when swapchain images support `COLOR_ATTACHMENT` and are
    /// rendered into directly; `false` selects the offscreen + copy path.
    supports_color_attachment: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PresentParams {
    row_r: [f32; 4],
    row_g: [f32; 4],
    row_b: [f32; 4],
    hdr_norm: [f32; 4],
    hdr_coeffs: [f32; 4],
    flags: [u32; 4],
    output: [u32; 4],
    hdr_peak: [f32; 4],
}

impl Default for PresentParams {
    fn default() -> Self {
        Self {
            row_r: [1.0, 0.0, 0.0, 0.0],
            row_g: [1.0, 0.0, 0.0, 0.0],
            row_b: [1.0, 0.0, 0.0, 0.0],
            hdr_norm: [1.0, 0.0, 1.0, 0.0],
            hdr_coeffs: [0.2126, 0.7152, 0.0722, 0.0],
            flags: [0, 0, 0, 0],
            output: [0, 0, 0, 0],
            hdr_peak: [DEFAULT_HDR_SOURCE_PEAK_NITS as f32, 0.0, 0.0, 0.0],
        }
    }
}

struct PlaneImage {
    image: vk::Image,
    view: vk::ImageView,
    memory: vk::DeviceMemory,
    format: vk::Format,
    extent: vk::Extent2D,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameSignature {
    width: u32,
    height: u32,
    nv12: bool,
}

struct FrameSlot {
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    image_available: vk::Semaphore,
    descriptor_set: vk::DescriptorSet,
    staging_buffer: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    staging_mapped: *mut u8,
    staging_size: vk::DeviceSize,
    planes: Vec<PlaneImage>,
    signature: Option<FrameSignature>,
}

struct PlaneUpload<'a> {
    format: vk::Format,
    extent: vk::Extent2D,
    stride: usize,
    row_bytes: usize,
    rows: u32,
    src: &'a [u8],
    staging_offset: vk::DeviceSize,
    byte_len: usize,
}

pub struct VulkanPresentRenderer {
    _entry: Entry,
    instance: Instance,
    surface_loader: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    physical_device: vk::PhysicalDevice,
    device: Device,
    graphics_queue: vk::Queue,
    present_queue: vk::Queue,
    graphics_family_index: u32,
    present_family_index: u32,
    swapchain_loader: ash::khr::swapchain::Device,
    swapchain: vk::SwapchainKHR,
    swapchain_format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
    image_views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
    render_pass: vk::RenderPass,
    render_pass_format: vk::Format,
    render_pass_final_layout: vk::ImageLayout,
    /// `true` when swapchain images are rendered into directly
    /// (`COLOR_ATTACHMENT` usage); `false` renders offscreen and copies into
    /// the swapchain (`TRANSFER_DST` usage).
    render_directly: bool,
    /// Earliest pipeline stage that touches the swapchain image each frame.
    swapchain_wait_stage: vk::PipelineStageFlags,
    /// Full-extent render targets backing the offscreen + copy path (one per
    /// swapchain image); empty on the direct path.
    offscreen_targets: Vec<PlaneImage>,
    descriptor_set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    command_pool: vk::CommandPool,
    render_finished: Vec<vk::Semaphore>,
    slots: Vec<FrameSlot>,
    current_frame: usize,
    config: VulkanPresentConfig,
    presented_frames: u64,
}

impl VulkanPresentRenderer {
    /// Creates a Vulkan swapchain presenter bound to `window` (Win32 only).
    ///
    /// YUV420p/NV12 frames are uploaded as GPU textures and converted in a
    /// fragment shader (including HDR tone mapping), then presented directly
    /// through a swapchain render pass. Devices whose graphics and present
    /// queues live in different families are supported (the swapchain is
    /// created in concurrent sharing mode); when swapchain images do not
    /// support `COLOR_ATTACHMENT` usage, frames are rendered into an
    /// offscreen target and copied into the swapchain. All Vulkan calls
    /// happen on the calling thread; keep the window alive as long as the
    /// renderer.
    pub fn new(window: &impl HasWindowHandle, config: VulkanPresentConfig) -> Result<Self> {
        let entry = unsafe {
            Entry::load().map_err(|err| backend_error(format!("failed to load Vulkan: {err}")))?
        };

        let available_extensions = unsafe { entry.enumerate_instance_extension_properties(None) }
            .map_err(|err| vk_error("enumerate instance extensions", err))?;

        for required in [ash::khr::surface::NAME, ash::khr::win32_surface::NAME] {
            let found = available_extensions.iter().any(|extension| {
                extension
                    .extension_name_as_c_str()
                    .map(|name| name == required)
                    .unwrap_or(false)
            });

            if !found {
                return Err(backend_error(format!(
                    "required Vulkan instance extension {:?} is not available",
                    required
                )));
            }
        }

        let app_name = c"media_playback_engine";
        let app_info = vk::ApplicationInfo::default()
            .application_name(app_name)
            .application_version(1)
            .engine_name(app_name)
            .engine_version(1)
            .api_version(vk::make_api_version(0, 1, 1, 0));

        let extension_names = [
            ash::khr::surface::NAME.as_ptr(),
            ash::khr::win32_surface::NAME.as_ptr(),
        ];
        let instance_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&extension_names);

        let instance = unsafe { entry.create_instance(&instance_info, None) }
            .map_err(|err| vk_error("create Vulkan instance", err))?;

        let surface_loader = ash::khr::surface::Instance::new(&entry, &instance);
        let win32_surface_loader = ash::khr::win32_surface::Instance::new(&entry, &instance);

        let window_handle = window
            .window_handle()
            .map_err(|err| backend_error(format!("failed to query window handle: {err}")))?;
        let RawWindowHandle::Win32(win32) = window_handle.as_raw() else {
            unsafe { instance.destroy_instance(None) };
            return Err(backend_error(
                "windowed Vulkan output currently requires a Win32 window handle".to_string(),
            ));
        };

        let hwnd = win32.hwnd.get();
        let hinstance = win32.hinstance.map(|value| value.get()).unwrap_or(0);

        let surface_info = vk::Win32SurfaceCreateInfoKHR::default()
            .hwnd(hwnd)
            .hinstance(hinstance);
        let surface =
            match unsafe { win32_surface_loader.create_win32_surface(&surface_info, None) } {
                Ok(surface) => surface,
                Err(err) => {
                    unsafe { instance.destroy_instance(None) };
                    return Err(vk_error("create Win32 Vulkan surface", err));
                }
            };

        let (physical_device, graphics_family_index, present_family_index) =
            match pick_physical_device(&instance, &surface_loader, surface) {
                Ok(picked) => picked,
                Err(err) => {
                    unsafe {
                        surface_loader.destroy_surface(surface, None);
                        instance.destroy_instance(None);
                    }
                    return Err(err);
                }
            };

        // One queue per distinct family; a single family that both renders
        // and presents is the common (and preferred) case.
        let mut family_indices = vec![graphics_family_index];
        if present_family_index != graphics_family_index {
            family_indices.push(present_family_index);
        }
        let queue_priorities = vec![vec![1.0_f32]; family_indices.len()];
        let queue_infos: Vec<vk::DeviceQueueCreateInfo> = family_indices
            .iter()
            .zip(&queue_priorities)
            .map(|(&family_index, priorities)| {
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family_index)
                    .queue_priorities(priorities)
            })
            .collect();
        let device_extension_names = [ash::khr::swapchain::NAME.as_ptr()];
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&device_extension_names);

        let device = match unsafe { instance.create_device(physical_device, &device_info, None) } {
            Ok(device) => device,
            Err(err) => {
                unsafe {
                    surface_loader.destroy_surface(surface, None);
                    instance.destroy_instance(None);
                }
                return Err(vk_error("create Vulkan device", err));
            }
        };
        let graphics_queue = unsafe { device.get_device_queue(graphics_family_index, 0) };
        let present_queue = if present_family_index == graphics_family_index {
            graphics_queue
        } else {
            unsafe { device.get_device_queue(present_family_index, 0) }
        };
        let swapchain_loader = ash::khr::swapchain::Device::new(&instance, &device);

        let mut renderer = Self {
            _entry: entry,
            instance,
            surface_loader,
            surface,
            physical_device,
            device,
            graphics_queue,
            present_queue,
            graphics_family_index,
            present_family_index,
            swapchain_loader,
            swapchain: vk::SwapchainKHR::null(),
            swapchain_format: vk::Format::B8G8R8A8_UNORM,
            extent: vk::Extent2D {
                width: 0,
                height: 0,
            },
            images: Vec::new(),
            image_views: Vec::new(),
            framebuffers: Vec::new(),
            render_pass: vk::RenderPass::null(),
            render_pass_format: vk::Format::UNDEFINED,
            render_pass_final_layout: vk::ImageLayout::UNDEFINED,
            render_directly: true,
            swapchain_wait_stage: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            offscreen_targets: Vec::new(),
            descriptor_set_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            sampler: vk::Sampler::null(),
            command_pool: vk::CommandPool::null(),
            render_finished: Vec::new(),
            slots: Vec::new(),
            current_frame: 0,
            config,
            presented_frames: 0,
        };

        // From here on, any failure drops `renderer` and frees what was built.
        renderer.recreate_swapchain(vk::Extent2D {
            width: 1280,
            height: 720,
        })?;
        renderer.create_descriptor_layout()?;
        renderer.create_sampler()?;
        renderer.create_pipeline_layout()?;
        renderer.create_pipeline()?;
        renderer.create_command_resources()?;

        Ok(renderer)
    }

    pub fn presented_frames(&self) -> u64 {
        self.presented_frames
    }

    pub fn extent(&self) -> vk::Extent2D {
        self.extent
    }

    pub fn swapchain_format(&self) -> vk::Format {
        self.swapchain_format
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }

        let requested = vk::Extent2D { width, height };
        if requested == self.extent {
            return Ok(());
        }

        self.recreate_swapchain(requested)
    }

    fn recreate_swapchain(&mut self, requested: vk::Extent2D) -> Result<()> {
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| vk_error("wait for device idle before swapchain resize", err))?;

        let old_swapchain = self.swapchain;
        let resources = create_swapchain(
            &self.surface_loader,
            &self.swapchain_loader,
            self.physical_device,
            self.surface,
            old_swapchain,
            requested,
            self.config.vsync,
            self.graphics_family_index,
            self.present_family_index,
        )?;

        if old_swapchain != vk::SwapchainKHR::null() {
            unsafe { self.swapchain_loader.destroy_swapchain(old_swapchain, None) };
        }

        self.destroy_render_targets();
        self.destroy_offscreen_targets();

        self.swapchain = resources.swapchain;
        self.swapchain_format = resources.format;
        self.extent = resources.extent;
        self.images = resources.images;
        self.render_directly = resources.supports_color_attachment;

        let final_layout = if self.render_directly {
            vk::ImageLayout::PRESENT_SRC_KHR
        } else {
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL
        };
        self.swapchain_wait_stage = if self.render_directly {
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
        } else {
            vk::PipelineStageFlags::TRANSFER
        };

        if self.render_pass == vk::RenderPass::null()
            || self.render_pass_format != self.swapchain_format
            || self.render_pass_final_layout != final_layout
        {
            if self.render_pass != vk::RenderPass::null() {
                unsafe { self.device.destroy_render_pass(self.render_pass, None) };
                self.render_pass = vk::RenderPass::null();
            }
            self.render_pass = create_render_pass(&self.device, self.swapchain_format, final_layout)?;
            self.render_pass_format = self.swapchain_format;
            self.render_pass_final_layout = final_layout;

            // The pipeline is compatible across render passes with identical
            // attachment formats, but a format change needs a new pipeline.
            if self.pipeline != vk::Pipeline::null() {
                unsafe { self.device.destroy_pipeline(self.pipeline, None) };
                self.pipeline = vk::Pipeline::null();
                self.create_pipeline()?;
            }
        }

        if !self.render_directly {
            self.create_offscreen_targets()?;
        }

        self.create_framebuffers()?;

        for semaphore in self.render_finished.drain(..) {
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
        let semaphore_info = vk::SemaphoreCreateInfo::default();
        self.render_finished = (0..self.images.len())
            .map(|_| unsafe { self.device.create_semaphore(&semaphore_info, None) })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| vk_error("recreate render-finished semaphores", err))?;

        Ok(())
    }

    /// Full-extent render targets for the offscreen + copy path, one per
    /// swapchain image so concurrently in-flight frames never share one.
    fn create_offscreen_targets(&mut self) -> Result<()> {
        self.offscreen_targets = (0..self.images.len())
            .map(|_| {
                create_plane_image(
                    &self.instance,
                    &self.device,
                    self.physical_device,
                    self.swapchain_format,
                    self.extent,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(())
    }

    fn destroy_offscreen_targets(&mut self) {
        for target in self.offscreen_targets.drain(..) {
            destroy_plane_image(&self.device, target);
        }
    }

    fn create_framebuffers(&mut self) -> Result<()> {
        let (views, framebuffers) = create_framebuffers(
            &self.device,
            self.render_pass,
            &self.images,
            &self.offscreen_targets,
            self.extent,
            self.swapchain_format,
            self.render_directly,
        )?;
        self.image_views = views;
        self.framebuffers = framebuffers;
        Ok(())
    }

    fn create_descriptor_layout(&mut self) -> Result<()> {
        self.descriptor_set_layout = create_descriptor_set_layout(&self.device)?;

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(3 * FRAMES_IN_FLIGHT as u32),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLER)
                .descriptor_count(FRAMES_IN_FLIGHT as u32),
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .pool_sizes(&pool_sizes)
            .max_sets(FRAMES_IN_FLIGHT as u32);
        self.descriptor_pool = unsafe { self.device.create_descriptor_pool(&pool_info, None) }
            .map_err(|err| vk_error("create descriptor pool", err))?;

        let layouts = vec![self.descriptor_set_layout; FRAMES_IN_FLIGHT];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.descriptor_pool)
            .set_layouts(&layouts);
        let descriptor_sets = unsafe { self.device.allocate_descriptor_sets(&allocate_info) }
            .map_err(|err| vk_error("allocate descriptor sets", err))?;

        self.slots = descriptor_sets
            .into_iter()
            .map(|descriptor_set| FrameSlot {
                command_buffer: vk::CommandBuffer::null(),
                fence: vk::Fence::null(),
                image_available: vk::Semaphore::null(),
                descriptor_set,
                staging_buffer: vk::Buffer::null(),
                staging_memory: vk::DeviceMemory::null(),
                staging_mapped: ptr::null_mut(),
                staging_size: 0,
                planes: Vec::new(),
                signature: None,
            })
            .collect();

        Ok(())
    }

    fn create_sampler(&mut self) -> Result<()> {
        self.sampler = create_present_sampler(&self.device, self.config.scaling)?;
        Ok(())
    }

    fn create_pipeline_layout(&mut self) -> Result<()> {
        self.pipeline_layout =
            create_present_pipeline_layout(&self.device, self.descriptor_set_layout)?;
        Ok(())
    }

    fn create_pipeline(&mut self) -> Result<()> {
        self.pipeline = create_graphics_pipeline(
            &self.device,
            self.render_pass,
            self.pipeline_layout,
        )?;
        Ok(())
    }

    fn create_command_resources(&mut self) -> Result<()> {
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(self.graphics_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        self.command_pool = unsafe { self.device.create_command_pool(&pool_info, None) }
            .map_err(|err| vk_error("create command pool", err))?;

        let allocate_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(FRAMES_IN_FLIGHT as u32);
        let command_buffers = unsafe { self.device.allocate_command_buffers(&allocate_info) }
            .map_err(|err| vk_error("allocate command buffers", err))?;

        let semaphore_info = vk::SemaphoreCreateInfo::default();
        let fence_info = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);

        for (slot, command_buffer) in self.slots.iter_mut().zip(command_buffers) {
            slot.command_buffer = command_buffer;
            slot.image_available = unsafe { self.device.create_semaphore(&semaphore_info, None) }
                .map_err(|err| vk_error("create image-available semaphore", err))?;
            slot.fence = unsafe { self.device.create_fence(&fence_info, None) }
                .map_err(|err| vk_error("create in-flight fence", err))?;
        }

        Ok(())
    }

    fn ensure_slot_resources(
        &mut self,
        slot_index: usize,
        frame: &RenderFrame,
        uploads: &[PlaneUpload<'_>],
    ) -> Result<()> {
        let signature = frame_signature(frame);
        let changed = self.slots[slot_index].signature != Some(signature)
            || self.slots[slot_index].planes.len() != uploads.len()
            || self.slots[slot_index]
                .planes
                .iter()
                .zip(uploads)
                .any(|(plane, upload)| {
                    plane.format != upload.format || plane.extent != upload.extent
                });

        if changed {
            for plane in self.slots[slot_index].planes.drain(..) {
                destroy_plane_image(&self.device, plane);
            }
            for upload in uploads {
                let plane = create_plane_image(
                    &self.instance,
                    &self.device,
                    self.physical_device,
                    upload.format,
                    upload.extent,
                    vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                )?;
                self.slots[slot_index].planes.push(plane);
            }
            self.update_descriptor_set(slot_index);
            self.slots[slot_index].signature = Some(signature);
        }

        let required = uploads
            .last()
            .map(|upload| upload.staging_offset + upload.byte_len as u64)
            .unwrap_or(0);
        if required > self.slots[slot_index].staging_size {
            self.destroy_slot_staging(slot_index);
            let (buffer, memory, mapped, size) = create_staging_buffer(
                &self.instance,
                &self.device,
                self.physical_device,
                required.max(1024),
            )?;
            let slot = &mut self.slots[slot_index];
            slot.staging_buffer = buffer;
            slot.staging_memory = memory;
            slot.staging_mapped = mapped;
            slot.staging_size = size;
        }

        Ok(())
    }

    fn update_descriptor_set(&self, slot_index: usize) {
        let slot = &self.slots[slot_index];
        let (Some(y), Some(u)) = (slot.planes.first(), slot.planes.get(1)) else {
            return;
        };
        let v_view = if slot.planes.len() > 2 {
            slot.planes[2].view
        } else {
            u.view
        };

        let y_info = [vk::DescriptorImageInfo::default()
            .image_view(y.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let u_info = [vk::DescriptorImageInfo::default()
            .image_view(u.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let v_info = [vk::DescriptorImageInfo::default()
            .image_view(v_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let sampler_info = [vk::DescriptorImageInfo::default().sampler(self.sampler)];

        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(slot.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .image_info(&y_info),
            vk::WriteDescriptorSet::default()
                .dst_set(slot.descriptor_set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .image_info(&u_info),
            vk::WriteDescriptorSet::default()
                .dst_set(slot.descriptor_set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .image_info(&v_info),
            vk::WriteDescriptorSet::default()
                .dst_set(slot.descriptor_set)
                .dst_binding(3)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .descriptor_count(1)
                .image_info(&sampler_info),
        ];
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    fn upload_to_staging(&self, slot_index: usize, uploads: &[PlaneUpload<'_>]) -> Result<()> {
        let slot = &self.slots[slot_index];
        if slot.staging_mapped.is_null() {
            return Err(backend_error(
                "staging buffer is not mapped for upload".to_string(),
            ));
        }

        for upload in uploads {
            let base = slot.staging_mapped as usize + upload.staging_offset as usize;
            for row in 0..upload.rows as usize {
                let src_start = row * upload.stride;
                let src_end = src_start + upload.row_bytes;
                if src_end > upload.src.len() {
                    return Err(backend_error(format!(
                        "plane row {row} exceeds source length {}",
                        upload.src.len()
                    )));
                }
                let dst = (base + row * upload.row_bytes) as *mut u8;
                unsafe {
                    ptr::copy_nonoverlapping(
                        upload.src.as_ptr().add(src_start),
                        dst,
                        upload.row_bytes,
                    );
                }
            }
        }

        Ok(())
    }

    fn record_frame(
        &self,
        slot_index: usize,
        image_index: u32,
        frame: &RenderFrame,
        uploads: &[PlaneUpload<'_>],
    ) -> Result<()> {
        let slot = &self.slots[slot_index];
        let command_buffer = slot.command_buffer;

        unsafe {
            self.device
                .reset_command_buffer(command_buffer, vk::CommandBufferResetFlags::empty())
                .map_err(|err| vk_error("reset command buffer", err))?;
            let begin_info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device
                .begin_command_buffer(command_buffer, &begin_info)
                .map_err(|err| vk_error("begin command buffer", err))?;
        }

        let to_transfer: Vec<vk::ImageMemoryBarrier> = slot
            .planes
            .iter()
            .map(|plane| {
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(plane.image)
                    .subresource_range(color_subresource_range())
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            })
            .collect();

        if !to_transfer.is_empty() {
            unsafe {
                self.device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_transfer,
                );
            }
        }

        for (plane, upload) in slot.planes.iter().zip(uploads) {
            let region = vk::BufferImageCopy::default()
                .buffer_offset(upload.staging_offset)
                .buffer_row_length(0)
                .buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .image_extent(vk::Extent3D {
                    width: upload.extent.width,
                    height: upload.extent.height,
                    depth: 1,
                });
            unsafe {
                self.device.cmd_copy_buffer_to_image(
                    command_buffer,
                    slot.staging_buffer,
                    plane.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            }
        }

        let to_shader: Vec<vk::ImageMemoryBarrier> = slot
            .planes
            .iter()
            .map(|plane| {
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(plane.image)
                    .subresource_range(color_subresource_range())
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
            })
            .collect();

        if !to_shader.is_empty() {
            unsafe {
                self.device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_shader,
                );
            }
        }

        let clear = vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [
                    self.config.clear_color[0] as f32 / 255.0,
                    self.config.clear_color[1] as f32 / 255.0,
                    self.config.clear_color[2] as f32 / 255.0,
                    self.config.clear_color[3] as f32 / 255.0,
                ],
            },
        };
        let render_area = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: self.extent,
        };
        let render_pass_info = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(self.framebuffers[image_index as usize])
            .render_area(render_area)
            .clear_values(std::slice::from_ref(&clear));

        unsafe {
            self.device.cmd_begin_render_pass(
                command_buffer,
                &render_pass_info,
                vk::SubpassContents::INLINE,
            );
            self.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline,
            );
            self.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.slots[slot_index].descriptor_set],
                &[],
            );

            let params = present_params(
                frame,
                self.config.tone_mapping,
                is_srgb_format(self.swapchain_format),
            );
            let param_bytes = std::slice::from_raw_parts(
                (&params as *const PresentParams).cast::<u8>(),
                PRESENT_PARAMS_SIZE as usize,
            );
            self.device.cmd_push_constants(
                command_buffer,
                self.pipeline_layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                param_bytes,
            );

            let (offset_x, offset_y, width, height) = video_rect(frame, self.extent);
            let viewport = vk::Viewport {
                x: offset_x as f32,
                y: offset_y as f32,
                width: width as f32,
                height: height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            self.device
                .cmd_set_viewport(command_buffer, 0, std::slice::from_ref(&viewport));
            let scissor = vk::Rect2D {
                offset: vk::Offset2D {
                    x: offset_x,
                    y: offset_y,
                },
                extent: vk::Extent2D { width, height },
            };
            self.device
                .cmd_set_scissor(command_buffer, 0, std::slice::from_ref(&scissor));

            self.device.cmd_draw(command_buffer, 3, 1, 0, 0);
            self.device.cmd_end_render_pass(command_buffer);

            if !self.render_directly {
                // The render pass wrote a full-extent offscreen target;
                // copy it into the swapchain image and hand the image back
                // to the presentation engine.
                let Some(target) = self.offscreen_targets.get(image_index as usize) else {
                    return Err(backend_error(
                        "offscreen render target missing for acquired swapchain image"
                            .to_string(),
                    ));
                };

                let to_copy_dst = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.images[image_index as usize])
                    .subresource_range(color_subresource_range())
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)];
                self.device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_copy_dst,
                );

                let region = vk::ImageCopy::default()
                    .src_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_offset(vk::Offset3D::default())
                    .dst_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .dst_offset(vk::Offset3D::default())
                    .extent(vk::Extent3D {
                        width: self.extent.width,
                        height: self.extent.height,
                        depth: 1,
                    });
                self.device.cmd_copy_image(
                    command_buffer,
                    target.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    self.images[image_index as usize],
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );

                let to_present = [vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.images[image_index as usize])
                    .subresource_range(color_subresource_range())
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty())];
                self.device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_present,
                );
            }

            self.device
                .end_command_buffer(command_buffer)
                .map_err(|err| vk_error("end command buffer", err))?;
        }

        Ok(())
    }

    pub fn present_frame(&mut self, frame: &RenderFrame) -> Result<()> {
        if frame.width == 0 || frame.height == 0 {
            return Err(backend_error(
                "cannot present a frame with zero dimensions".to_string(),
            ));
        }

        let slot_index = self.current_frame;
        unsafe {
            self.device
                .wait_for_fences(&[self.slots[slot_index].fence], true, u64::MAX)
                .map_err(|err| vk_error("wait for in-flight frame", err))?;
        }

        let (uploads, _staging_bytes) = build_plane_uploads(frame)?;
        self.ensure_slot_resources(slot_index, frame, &uploads)?;
        self.upload_to_staging(slot_index, &uploads)?;

        let (image_index, _suboptimal) = match unsafe {
            self.swapchain_loader.acquire_next_image(
                self.swapchain,
                u64::MAX,
                self.slots[slot_index].image_available,
                vk::Fence::null(),
            )
        } {
            Ok(result) => result,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                let extent = self.extent;
                self.recreate_swapchain(extent)?;
                return Ok(());
            }
            Err(err) => return Err(vk_error("acquire swapchain image", err)),
        };

        unsafe {
            self.device
                .reset_fences(&[self.slots[slot_index].fence])
                .map_err(|err| vk_error("reset in-flight fence", err))?;
        }

        self.record_frame(slot_index, image_index, frame, &uploads)?;

        let wait_semaphores = [self.slots[slot_index].image_available];
        let wait_stages = [self.swapchain_wait_stage];
        let signal_semaphores = [self.render_finished[image_index as usize]];
        let command_buffers = [self.slots[slot_index].command_buffer];
        let submit_info = vk::SubmitInfo::default()
            .wait_semaphores(&wait_semaphores)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&command_buffers)
            .signal_semaphores(&signal_semaphores);

        unsafe {
            self.device
                .queue_submit(
                    self.graphics_queue,
                    &[submit_info],
                    self.slots[slot_index].fence,
                )
                .map_err(|err| vk_error("submit frame", err))?;
        }

        let swapchains = [self.swapchain];
        let image_indices = [image_index];
        let present_info = vk::PresentInfoKHR::default()
            .wait_semaphores(&signal_semaphores)
            .swapchains(&swapchains)
            .image_indices(&image_indices);

        let present_result =
            unsafe { self.swapchain_loader.queue_present(self.present_queue, &present_info) };

        match present_result {
            Ok(_) => {}
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR) => {
                let extent = self.extent;
                self.recreate_swapchain(extent)?;
                return Ok(());
            }
            Err(err) => return Err(vk_error("present swapchain image", err)),
        }

        self.presented_frames = self.presented_frames.saturating_add(1);
        self.current_frame = (slot_index + 1) % self.slots.len().max(1);
        Ok(())
    }

    fn destroy_slot_staging(&mut self, slot_index: usize) {
        let slot = &mut self.slots[slot_index];
        unsafe {
            if !slot.staging_mapped.is_null() {
                self.device.unmap_memory(slot.staging_memory);
                slot.staging_mapped = ptr::null_mut();
            }
            if slot.staging_buffer != vk::Buffer::null() {
                self.device.destroy_buffer(slot.staging_buffer, None);
                slot.staging_buffer = vk::Buffer::null();
            }
            if slot.staging_memory != vk::DeviceMemory::null() {
                self.device.free_memory(slot.staging_memory, None);
                slot.staging_memory = vk::DeviceMemory::null();
            }
            slot.staging_size = 0;
        }
    }

    fn destroy_render_targets(&mut self) {
        unsafe {
            for framebuffer in self.framebuffers.drain(..) {
                self.device.destroy_framebuffer(framebuffer, None);
            }
            for view in self.image_views.drain(..) {
                self.device.destroy_image_view(view, None);
            }
        }
        self.images.clear();
    }
}

impl Drop for VulkanPresentRenderer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();

            for slot_index in 0..self.slots.len() {
                self.destroy_slot_staging(slot_index);
                for plane in self.slots[slot_index].planes.drain(..) {
                    destroy_plane_image(&self.device, plane);
                }
            }

            if self.pipeline != vk::Pipeline::null() {
                self.device.destroy_pipeline(self.pipeline, None);
            }
            if self.pipeline_layout != vk::PipelineLayout::null() {
                self.device.destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.sampler != vk::Sampler::null() {
                self.device.destroy_sampler(self.sampler, None);
            }
            if self.descriptor_pool != vk::DescriptorPool::null() {
                self.device.destroy_descriptor_pool(self.descriptor_pool, None);
            }
            if self.descriptor_set_layout != vk::DescriptorSetLayout::null() {
                self.device
                    .destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            }
            if self.command_pool != vk::CommandPool::null() {
                self.device.destroy_command_pool(self.command_pool, None);
            }

            self.destroy_render_targets();
            self.destroy_offscreen_targets();

            for slot in self.slots.iter() {
                if slot.image_available != vk::Semaphore::null() {
                    self.device.destroy_semaphore(slot.image_available, None);
                }
                if slot.fence != vk::Fence::null() {
                    self.device.destroy_fence(slot.fence, None);
                }
            }
            for semaphore in self.render_finished.drain(..) {
                self.device.destroy_semaphore(semaphore, None);
            }

            if self.render_pass != vk::RenderPass::null() {
                self.device.destroy_render_pass(self.render_pass, None);
            }
            if self.swapchain != vk::SwapchainKHR::null() {
                self.swapchain_loader
                    .destroy_swapchain(self.swapchain, None);
            }

            self.device.destroy_device(None);
            self.surface_loader.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

fn frame_signature(frame: &RenderFrame) -> FrameSignature {
    FrameSignature {
        width: frame.width,
        height: frame.height,
        nv12: matches!(&frame.planes, crate::decoder::VideoPlanes::Nv12 { .. }),
    }
}

fn display_width_of(frame: &RenderFrame) -> f64 {
    let (num, den) = frame.sample_aspect_ratio;
    if num > 0 && den > 0 && num != den {
        let scaled = f64::from(frame.width) * f64::from(num) / f64::from(den);
        if scaled >= 1.0 {
            return scaled.round();
        }
    }
    f64::from(frame.width)
}

fn video_rect(frame: &RenderFrame, extent: vk::Extent2D) -> (i32, i32, u32, u32) {
    let display_width = display_width_of(frame);
    let scale = (f64::from(extent.width) / display_width)
        .min(f64::from(extent.height) / f64::from(frame.height));
    if !scale.is_finite() || scale <= 0.0 {
        return (0, 0, extent.width, extent.height);
    }

    let scaled_width = ((display_width * scale).round() as u32).clamp(1, extent.width);
    let scaled_height =
        ((f64::from(frame.height) * scale).round() as u32).clamp(1, extent.height);
    let offset_x = (extent.width - scaled_width) / 2;
    let offset_y = (extent.height - scaled_height) / 2;
    (offset_x as i32, offset_y as i32, scaled_width, scaled_height)
}

fn present_params(
    frame: &RenderFrame,
    tone_mapping: ToneMappingMode,
    linear_output: bool,
) -> PresentParams {
    let (mut y_scale, mut y_offset) = (1.0_f32, 0.0_f32);
    let (rv, gu, gv, bu) = sdr_coefficients(frame.color_space, frame.color_range);
    if frame.color_range == ColorRange::Limited {
        let scale = 76_310.0_f32 / 65_536.0;
        y_scale = scale;
        y_offset = -16.0 * scale;
    }

    let (hdr_y_scale, hdr_y_offset, hdr_c_scale, hdr_c_offset) = match frame.color_range {
        ColorRange::Limited => (
            255.0 / 219.0,
            -16.0 / 219.0,
            255.0 / 224.0,
            -128.0 / 224.0,
        ),
        ColorRange::Full => (1.0, 0.0, 1.0, -128.0 / 255.0),
    };

    let (kr, kb) = hdr_coefficients(frame.color_space);
    let kg = 1.0 - kr - kb;

    let transfer = match frame.color_transfer {
        ColorTransfer::Sdr => 0,
        ColorTransfer::Hdr10 => 1,
        ColorTransfer::Hlg => 2,
    };
    let tone_mode = match tone_mapping {
        ToneMappingMode::Bt2390 => 0,
        ToneMappingMode::Clip => 1,
    };
    let format = if matches!(&frame.planes, crate::decoder::VideoPlanes::Nv12 { .. }) {
        1
    } else {
        0
    };
    let gamut2020 = u32::from(frame.color_space == ColorSpace::Bt2020);

    // Tone-mapping source peak: the source's declared MaxCLL or mastering
    // display peak, falling back to the 1000 cd/m2 default.
    let source_peak = frame
        .hdr_metadata
        .map(|metadata| metadata.source_peak_or(DEFAULT_HDR_SOURCE_PEAK_NITS))
        .unwrap_or(DEFAULT_HDR_SOURCE_PEAK_NITS) as f32;

    PresentParams {
        row_r: [y_scale, 0.0, rv, y_offset],
        row_g: [y_scale, -gu, -gv, y_offset],
        row_b: [y_scale, bu, 0.0, y_offset],
        hdr_norm: [hdr_y_scale, hdr_y_offset, hdr_c_scale, hdr_c_offset],
        hdr_coeffs: [kr, kg, kb, 0.0],
        flags: [transfer, tone_mode, format, gamut2020],
        output: [u32::from(linear_output), 0, 0, 0],
        hdr_peak: [source_peak, 0.0, 0.0, 0.0],
    }
}

fn is_srgb_format(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_SRGB
            | vk::Format::R8G8B8A8_SRGB
            | vk::Format::A8B8G8R8_SRGB_PACK32
    )
}

fn hdr_coefficients(color_space: ColorSpace) -> (f32, f32) {
    match color_space {
        ColorSpace::Bt601 => (0.299, 0.114),
        ColorSpace::Bt709 => (0.2126, 0.0722),
        ColorSpace::Bt2020 => (0.2627, 0.0593),
    }
}

fn sdr_coefficients(color_space: ColorSpace, color_range: ColorRange) -> (f32, f32, f32, f32) {
    let (rv, gu, gv, bu) = match (color_space, color_range) {
        (ColorSpace::Bt601, ColorRange::Limited) => (104_586, 25_680, 53_279, 132_201),
        (ColorSpace::Bt601, ColorRange::Full) => (91_881, 22_554, 46_802, 116_130),
        (ColorSpace::Bt709, ColorRange::Limited) => (117_489, 13_975, 34_925, 138_439),
        (ColorSpace::Bt709, ColorRange::Full) => (103_188, 12_274, 30_680, 121_617),
        (ColorSpace::Bt2020, ColorRange::Limited) => (110_014, 12_277, 42_626, 140_363),
        (ColorSpace::Bt2020, ColorRange::Full) => (96_650, 10_784, 37_444, 123_282),
    };
    (
        rv as f32 / 65_536.0,
        gu as f32 / 65_536.0,
        gv as f32 / 65_536.0,
        bu as f32 / 65_536.0,
    )
}

fn build_plane_uploads(frame: &RenderFrame) -> Result<(Vec<PlaneUpload<'_>>, vk::DeviceSize)> {
    let chroma_width = frame.width / 2 + u32::from(frame.width % 2 != 0);
    let chroma_height = frame.height / 2 + u32::from(frame.height % 2 != 0);
    let y_extent = vk::Extent2D {
        width: frame.width,
        height: frame.height,
    };
    let c_extent = vk::Extent2D {
        width: chroma_width.max(1),
        height: chroma_height.max(1),
    };

    let mut uploads = Vec::with_capacity(3);
    let mut total: vk::DeviceSize = 0;

    match &frame.planes {
        crate::decoder::VideoPlanes::Yuv420p { y, u, v } => {
            uploads.push(plane_upload(
                vk::Format::R8_UNORM,
                y_extent,
                y,
                frame.width as usize,
                &mut total,
            )?);
            uploads.push(plane_upload(
                vk::Format::R8_UNORM,
                c_extent,
                u,
                c_extent.width as usize,
                &mut total,
            )?);
            uploads.push(plane_upload(
                vk::Format::R8_UNORM,
                c_extent,
                v,
                c_extent.width as usize,
                &mut total,
            )?);
        }
        crate::decoder::VideoPlanes::Nv12 { y, uv } => {
            uploads.push(plane_upload(
                vk::Format::R8_UNORM,
                y_extent,
                y,
                frame.width as usize,
                &mut total,
            )?);
            uploads.push(plane_upload(
                vk::Format::R8G8_UNORM,
                c_extent,
                uv,
                c_extent.width as usize * 2,
                &mut total,
            )?);
        }
    }

    Ok((uploads, total))
}

fn plane_upload<'a>(
    format: vk::Format,
    extent: vk::Extent2D,
    plane: &'a VideoPlane,
    row_bytes: usize,
    total: &mut vk::DeviceSize,
) -> Result<PlaneUpload<'a>> {
    let rows = extent.height;
    if plane.stride < row_bytes {
        return Err(backend_error(format!(
            "plane stride {} is smaller than required {row_bytes}",
            plane.stride
        )));
    }
    if rows > 0 {
        let needed = (rows as usize - 1) * plane.stride + row_bytes;
        if plane.bytes.len() < needed {
            return Err(backend_error(format!(
                "plane has {} bytes but requires at least {needed}",
                plane.bytes.len()
            )));
        }
    }

    let offset = align_up(*total, 8);
    let byte_len = row_bytes * rows as usize;
    *total = offset + byte_len as u64;

    Ok(PlaneUpload {
        format,
        extent,
        stride: plane.stride,
        row_bytes,
        rows,
        src: &plane.bytes,
        staging_offset: offset,
        byte_len,
    })
}

fn align_up(value: vk::DeviceSize, alignment: vk::DeviceSize) -> vk::DeviceSize {
    if alignment <= 1 {
        return value;
    }
    let remainder = value % alignment;
    if remainder == 0 {
        value
    } else {
        value.saturating_add(alignment - remainder)
    }
}

fn create_plane_image(
    instance: &Instance,
    device: &Device,
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
    extent: vk::Extent2D,
    usage: vk::ImageUsageFlags,
) -> Result<PlaneImage> {
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width: extent.width.max(1),
            height: extent.height.max(1),
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);

    let image = unsafe { device.create_image(&image_info, None) }
        .map_err(|err| vk_error("create plane image", err))?;
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let memory_type_index = find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )?;
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type_index);
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(err) => {
            unsafe { device.destroy_image(image, None) };
            return Err(vk_error("allocate plane image memory", err));
        }
    };
    if let Err(err) = unsafe { device.bind_image_memory(image, memory, 0) } {
        unsafe {
            device.free_memory(memory, None);
            device.destroy_image(image, None);
        }
        return Err(vk_error("bind plane image memory", err));
    }

    let view_info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .components(vk::ComponentMapping::default())
        .subresource_range(color_subresource_range());
    let view = match unsafe { device.create_image_view(&view_info, None) } {
        Ok(view) => view,
        Err(err) => {
            unsafe {
                device.free_memory(memory, None);
                device.destroy_image(image, None);
            }
            return Err(vk_error("create plane image view", err));
        }
    };

    Ok(PlaneImage {
        image,
        view,
        memory,
        format,
        extent,
    })
}

fn destroy_plane_image(device: &Device, plane: PlaneImage) {
    unsafe {
        if plane.view != vk::ImageView::null() {
            device.destroy_image_view(plane.view, None);
        }
        if plane.image != vk::Image::null() {
            device.destroy_image(plane.image, None);
        }
        if plane.memory != vk::DeviceMemory::null() {
            device.free_memory(plane.memory, None);
        }
    }
}

fn create_descriptor_set_layout(device: &Device) -> Result<vk::DescriptorSetLayout> {
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(3)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ];
    let layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    unsafe { device.create_descriptor_set_layout(&layout_info, None) }
        .map_err(|err| vk_error("create descriptor set layout", err))
}

fn create_present_sampler(device: &Device, scaling: ScalingMode) -> Result<vk::Sampler> {
    let filter = match scaling {
        ScalingMode::Bilinear => vk::Filter::LINEAR,
        ScalingMode::Nearest => vk::Filter::NEAREST,
    };
    let info = vk::SamplerCreateInfo::default()
        .mag_filter(filter)
        .min_filter(filter)
        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .anisotropy_enable(false)
        .max_anisotropy(1.0)
        .compare_enable(false)
        .border_color(vk::BorderColor::FLOAT_OPAQUE_BLACK)
        .unnormalized_coordinates(false);
    unsafe { device.create_sampler(&info, None) }
        .map_err(|err| vk_error("create sampler", err))
}

fn create_present_pipeline_layout(
    device: &Device,
    set_layout: vk::DescriptorSetLayout,
) -> Result<vk::PipelineLayout> {
    let set_layouts = [set_layout];
    let push_ranges = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)
        .offset(0)
        .size(PRESENT_PARAMS_SIZE)];
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&set_layouts)
        .push_constant_ranges(&push_ranges);
    unsafe { device.create_pipeline_layout(&info, None) }
        .map_err(|err| vk_error("create pipeline layout", err))
}

fn create_render_pass(
    device: &Device,
    format: vk::Format,
    final_layout: vk::ImageLayout,
) -> Result<vk::RenderPass> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(final_layout);

    let color_reference = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);

    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(std::slice::from_ref(&color_reference));

    let dependencies = [
        vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE),
        vk::SubpassDependency::default()
            .src_subpass(0)
            .dst_subpass(vk::SUBPASS_EXTERNAL)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
    ];

    let info = vk::RenderPassCreateInfo::default()
        .attachments(std::slice::from_ref(&attachment))
        .subpasses(std::slice::from_ref(&subpass))
        .dependencies(&dependencies);

    unsafe { device.create_render_pass(&info, None) }
        .map_err(|err| vk_error("create render pass", err))
}

fn create_framebuffers(
    device: &Device,
    render_pass: vk::RenderPass,
    images: &[vk::Image],
    offscreen_targets: &[PlaneImage],
    extent: vk::Extent2D,
    format: vk::Format,
    render_directly: bool,
) -> Result<(Vec<vk::ImageView>, Vec<vk::Framebuffer>)> {
    let mut views = Vec::with_capacity(images.len());
    let mut framebuffers = Vec::with_capacity(images.len());

    for (index, &image) in images.iter().enumerate() {
        // On the direct path each swapchain image gets its own view; on the
        // offscreen path the framebuffer attaches the matching offscreen
        // target (whose view outlives the framebuffer).
        let (attachment, owned_view) = if render_directly {
            let view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(color_subresource_range());
            match unsafe { device.create_image_view(&view_info, None) } {
                Ok(view) => (view, Some(view)),
                Err(err) => {
                    for view in views.drain(..) {
                        unsafe { device.destroy_image_view(view, None) };
                    }
                    return Err(vk_error("create swapchain image view", err));
                }
            }
        } else {
            let Some(target) = offscreen_targets.get(index) else {
                for view in views.drain(..) {
                    unsafe { device.destroy_image_view(view, None) };
                }
                return Err(backend_error(
                    "offscreen render target missing for framebuffer".to_string(),
                ));
            };
            (target.view, None)
        };

        let framebuffer_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(std::slice::from_ref(&attachment))
            .width(extent.width)
            .height(extent.height)
            .layers(1);
        match unsafe { device.create_framebuffer(&framebuffer_info, None) } {
            Ok(framebuffer) => {
                if let Some(view) = owned_view {
                    views.push(view);
                }
                framebuffers.push(framebuffer);
            }
            Err(err) => {
                if let Some(view) = owned_view {
                    unsafe { device.destroy_image_view(view, None) };
                }
                for view in views.drain(..) {
                    unsafe { device.destroy_image_view(view, None) };
                }
                for framebuffer in framebuffers.drain(..) {
                    unsafe { device.destroy_framebuffer(framebuffer, None) };
                }
                return Err(vk_error("create framebuffer", err));
            }
        }
    }

    Ok((views, framebuffers))
}

fn create_graphics_pipeline(
    device: &Device,
    render_pass: vk::RenderPass,
    pipeline_layout: vk::PipelineLayout,
) -> Result<vk::Pipeline> {
    let vert_words = ash::util::read_spv(&mut std::io::Cursor::new(PRESENT_VERT_SPV))
        .map_err(|err| backend_error(format!("read vertex SPIR-V: {err}")))?;
    let frag_words = ash::util::read_spv(&mut std::io::Cursor::new(PRESENT_FRAG_SPV))
        .map_err(|err| backend_error(format!("read fragment SPIR-V: {err}")))?;

    let vert_info = vk::ShaderModuleCreateInfo::default().code(&vert_words);
    let vert_module = unsafe { device.create_shader_module(&vert_info, None) }
        .map_err(|err| vk_error("create vertex shader module", err))?;
    let frag_info = vk::ShaderModuleCreateInfo::default().code(&frag_words);
    let frag_module = match unsafe { device.create_shader_module(&frag_info, None) } {
        Ok(module) => module,
        Err(err) => {
            unsafe { device.destroy_shader_module(vert_module, None) };
            return Err(vk_error("create fragment shader module", err));
        }
    };

    let entry_points = [c"vs_main", c"fs_main"];
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vert_module)
            .name(entry_points[0]),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag_module)
            .name(entry_points[1]),
    ];

    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST)
        .primitive_restart_enable(false);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
        .depth_clamp_enable(false)
        .rasterizer_discard_enable(false)
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .depth_bias_enable(false)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1)
        .sample_shading_enable(false);
    let color_blend_attachment = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(false)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
        .logic_op_enable(false)
        .attachments(std::slice::from_ref(&color_blend_attachment));
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic_state =
        vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

    let pipeline_info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .color_blend_state(&color_blend)
        .dynamic_state(&dynamic_state)
        .layout(pipeline_layout)
        .render_pass(render_pass)
        .subpass(0);

    let pipeline_result = unsafe {
        device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            std::slice::from_ref(&pipeline_info),
            None,
        )
    };

    unsafe {
        device.destroy_shader_module(frag_module, None);
        device.destroy_shader_module(vert_module, None);
    }

    match pipeline_result {
        Ok(mut pipelines) if !pipelines.is_empty() => Ok(pipelines.remove(0)),
        Ok(_) => Err(backend_error(
            "graphics pipeline creation returned no pipelines".to_string(),
        )),
        Err((_, err)) => Err(vk_error("create graphics pipeline", err)),
    }
}

fn create_staging_buffer(
    instance: &Instance,
    device: &Device,
    physical_device: vk::PhysicalDevice,
    size: vk::DeviceSize,
) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8, vk::DeviceSize)> {
    if size == 0 {
        return Err(backend_error(
            "cannot create a zero-sized staging buffer".to_string(),
        ));
    }

    let buffer_info = vk::BufferCreateInfo::default()
        .size(size)
        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buffer = unsafe { device.create_buffer(&buffer_info, None) }
        .map_err(|err| vk_error("create staging buffer", err))?;
    let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };

    let memory_type_index = find_memory_type(
        instance,
        physical_device,
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )?;

    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type_index);
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(err) => {
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(vk_error("allocate staging buffer memory", err));
        }
    };

    if let Err(err) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
        unsafe {
            device.free_memory(memory, None);
            device.destroy_buffer(buffer, None);
        }
        return Err(vk_error("bind staging buffer memory", err));
    }

    let mapped = match unsafe { device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) } {
        Ok(mapped) => mapped as *mut u8,
        Err(err) => {
            unsafe {
                device.free_memory(memory, None);
                device.destroy_buffer(buffer, None);
            }
            return Err(vk_error("map staging buffer memory", err));
        }
    };

    Ok((buffer, memory, mapped, size))
}

/// Picks a device and the queue families to use. A family that both renders
/// and presents is preferred; otherwise the first graphics family is paired
/// with the first present-capable family (possibly on different devices).
fn pick_physical_device(
    instance: &Instance,
    surface_loader: &ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
) -> Result<(vk::PhysicalDevice, u32, u32)> {
    let devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|err| vk_error("enumerate physical devices", err))?;

    let mut best_combined: Option<(vk::PhysicalDevice, u32, u32)> = None;
    let mut best_split: Option<(vk::PhysicalDevice, u32, u32, u32)> = None;

    for device in devices {
        if !device_supports_extension(instance, device, ash::khr::swapchain::NAME) {
            continue;
        }

        let properties = unsafe { instance.get_physical_device_properties(device) };
        let queue_families =
            unsafe { instance.get_physical_device_queue_family_properties(device) };

        let mut combined: Option<u32> = None;
        let mut graphics_family: Option<u32> = None;
        let mut present_family: Option<u32> = None;
        for (index, family) in queue_families.iter().enumerate() {
            let index = index as u32;
            let present_supported = unsafe {
                surface_loader.get_physical_device_surface_support(device, index, surface)
            }
            .unwrap_or(false);

            if family.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                if graphics_family.is_none() {
                    graphics_family = Some(index);
                }
                if present_supported && combined.is_none() {
                    combined = Some(index);
                }
            }
            if present_supported && present_family.is_none() {
                present_family = Some(index);
            }
        }

        let score = match properties.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => 3,
            vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
            _ => 0,
        };

        if let Some(family) = combined {
            let replace = best_combined
                .map(|(_, _, best_score)| score > best_score)
                .unwrap_or(true);
            if replace {
                best_combined = Some((device, family, score));
            }
        } else if let (Some(graphics), Some(present)) = (graphics_family, present_family) {
            let replace = best_split
                .map(|(_, _, _, best_score)| score > best_score)
                .unwrap_or(true);
            if replace {
                best_split = Some((device, graphics, present, score));
            }
        }
    }

    if let Some((device, family, _)) = best_combined {
        return Ok((device, family, family));
    }
    if let Some((device, graphics, present, _)) = best_split {
        return Ok((device, graphics, present));
    }

    Err(backend_error(
        "no Vulkan device with graphics and present support was found".to_string(),
    ))
}

fn device_supports_extension(
    instance: &Instance,
    device: vk::PhysicalDevice,
    extension: &CStr,
) -> bool {
    let Ok(extensions) = (unsafe { instance.enumerate_device_extension_properties(device) }) else {
        return false;
    };

    extensions.iter().any(|properties| {
        properties
            .extension_name_as_c_str()
            .map(|name| name == extension)
            .unwrap_or(false)
    })
}

#[allow(clippy::too_many_arguments)]
fn create_swapchain(
    surface_loader: &ash::khr::surface::Instance,
    swapchain_loader: &ash::khr::swapchain::Device,
    physical_device: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
    old_swapchain: vk::SwapchainKHR,
    requested_extent: vk::Extent2D,
    vsync: bool,
    graphics_family_index: u32,
    present_family_index: u32,
) -> Result<SwapchainResources> {
    let capabilities = unsafe {
        surface_loader.get_physical_device_surface_capabilities(physical_device, surface)
    }
    .map_err(|err| vk_error("query surface capabilities", err))?;
    let formats =
        unsafe { surface_loader.get_physical_device_surface_formats(physical_device, surface) }
            .map_err(|err| vk_error("query surface formats", err))?;
    let present_modes = unsafe {
        surface_loader.get_physical_device_surface_present_modes(physical_device, surface)
    }
    .map_err(|err| vk_error("query surface present modes", err))?;

    if formats.is_empty() {
        return Err(backend_error(
            "surface reports no supported formats".to_string(),
        ));
    }

    // Render directly when the swapchain images can be color attachments;
    // otherwise copy from an offscreen render target into the transfer-dst
    // swapchain image.
    let (usage, supports_color_attachment) =
        if capabilities
            .supported_usage_flags
            .contains(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        {
            (vk::ImageUsageFlags::COLOR_ATTACHMENT, true)
        } else if capabilities
            .supported_usage_flags
            .contains(vk::ImageUsageFlags::TRANSFER_DST)
        {
            (vk::ImageUsageFlags::TRANSFER_DST, false)
        } else {
            return Err(backend_error(
                "swapchain images support neither COLOR_ATTACHMENT nor TRANSFER_DST usage"
                    .to_string(),
            ));
        };

    let format = choose_surface_format(&formats);
    let present_mode = choose_present_mode(&present_modes, vsync);
    let extent = choose_extent(&capabilities, requested_extent);

    // Concurrent sharing lets the presentation engine and the graphics queue
    // own the images together when they live in different families.
    let (sharing_mode, queue_family_indices): (vk::SharingMode, Vec<u32>) =
        if graphics_family_index != present_family_index {
            (
                vk::SharingMode::CONCURRENT,
                vec![graphics_family_index, present_family_index],
            )
        } else {
            (vk::SharingMode::EXCLUSIVE, Vec::new())
        };

    let mut min_image_count = capabilities.min_image_count.saturating_add(1);
    if capabilities.max_image_count > 0 {
        min_image_count = min_image_count.min(capabilities.max_image_count);
    }

    let composite_alpha = choose_composite_alpha(capabilities.supported_composite_alpha);

    let create_info = vk::SwapchainCreateInfoKHR::default()
        .surface(surface)
        .min_image_count(min_image_count)
        .image_format(format.format)
        .image_color_space(format.color_space)
        .image_extent(extent)
        .image_array_layers(1)
        .image_usage(usage)
        .queue_family_indices(&queue_family_indices)
        .image_sharing_mode(sharing_mode)
        .pre_transform(capabilities.current_transform)
        .composite_alpha(composite_alpha)
        .present_mode(present_mode)
        .clipped(true)
        .old_swapchain(old_swapchain);

    let swapchain = unsafe { swapchain_loader.create_swapchain(&create_info, None) }
        .map_err(|err| vk_error("create swapchain", err))?;
    let images = unsafe { swapchain_loader.get_swapchain_images(swapchain) }
        .map_err(|err| vk_error("get swapchain images", err))?;

    Ok(SwapchainResources {
        swapchain,
        format: format.format,
        extent,
        images,
        supports_color_attachment,
    })
}

/// Prefers `*_SRGB` targets so the hardware performs the sRGB encode once and
/// the shader can output linear values; UNORM targets are still supported and
/// get the encode from the shader.
fn choose_surface_format(formats: &[vk::SurfaceFormatKHR]) -> vk::SurfaceFormatKHR {
    if formats.len() == 1 && formats[0].format == vk::Format::UNDEFINED {
        return vk::SurfaceFormatKHR {
            format: vk::Format::B8G8R8A8_SRGB,
            color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
        };
    }

    let preferred = [
        vk::Format::B8G8R8A8_SRGB,
        vk::Format::R8G8B8A8_SRGB,
        vk::Format::B8G8R8A8_UNORM,
        vk::Format::R8G8B8A8_UNORM,
    ];

    for candidate in preferred {
        if let Some(found) = formats.iter().find(|format| format.format == candidate) {
            return *found;
        }
    }

    formats[0]
}

fn choose_present_mode(modes: &[vk::PresentModeKHR], vsync: bool) -> vk::PresentModeKHR {
    if vsync {
        return vk::PresentModeKHR::FIFO;
    }

    for candidate in [
        vk::PresentModeKHR::MAILBOX,
        vk::PresentModeKHR::IMMEDIATE,
        vk::PresentModeKHR::FIFO,
    ] {
        if modes.contains(&candidate) {
            return candidate;
        }
    }

    vk::PresentModeKHR::FIFO
}

fn choose_extent(
    capabilities: &vk::SurfaceCapabilitiesKHR,
    requested: vk::Extent2D,
) -> vk::Extent2D {
    if capabilities.current_extent.width != u32::MAX {
        return capabilities.current_extent;
    }

    vk::Extent2D {
        width: requested.width.clamp(
            capabilities.min_image_extent.width,
            capabilities.max_image_extent.width,
        ),
        height: requested.height.clamp(
            capabilities.min_image_extent.height,
            capabilities.max_image_extent.height,
        ),
    }
}

fn choose_composite_alpha(supported: vk::CompositeAlphaFlagsKHR) -> vk::CompositeAlphaFlagsKHR {
    for candidate in [
        vk::CompositeAlphaFlagsKHR::OPAQUE,
        vk::CompositeAlphaFlagsKHR::INHERIT,
        vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
        vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
    ] {
        if supported.contains(candidate) {
            return candidate;
        }
    }

    vk::CompositeAlphaFlagsKHR::OPAQUE
}

fn find_memory_type(
    instance: &Instance,
    physical_device: vk::PhysicalDevice,
    type_bits: u32,
    required_flags: vk::MemoryPropertyFlags,
) -> Result<u32> {
    let properties = unsafe { instance.get_physical_device_memory_properties(physical_device) };

    for index in 0..properties.memory_type_count {
        let supported = type_bits & (1 << index) != 0;
        let has_flags = properties.memory_types[index as usize]
            .property_flags
            .contains(required_flags);

        if supported && has_flags {
            return Ok(index);
        }
    }

    Err(backend_error(
        "no suitable Vulkan memory type available".to_string(),
    ))
}

fn color_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

fn vk_error(context: &'static str, error: vk::Result) -> EngineError {
    backend_error(format!("{context}: {error:?}"))
}

fn backend_error(message: String) -> EngineError {
    EngineError::Backend {
        component: "vulkan-present",
        message,
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        Base, ColorRange, ColorSpace, ColorTransfer, HdrMetadata, MediaTime, VideoPixelFormat,
    };
    use crate::decoder::{VideoPlane, VideoPlanes};

    struct Gpu {
        _entry: Entry,
        instance: Instance,
        device: Device,
        physical_device: vk::PhysicalDevice,
        queue: vk::Queue,
        queue_family_index: u32,
    }

    impl Drop for Gpu {
        fn drop(&mut self) {
            unsafe {
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            }
        }
    }

    fn init_gpu() -> Option<Gpu> {
        let entry = unsafe { Entry::load().ok()? };
        let app_info = vk::ApplicationInfo::default()
            .api_version(vk::make_api_version(0, 1, 1, 0));
        let instance_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&instance_info, None).ok()? };

        let devices = match unsafe { instance.enumerate_physical_devices() } {
            Ok(devices) => devices,
            Err(_) => {
                unsafe { instance.destroy_instance(None) };
                return None;
            }
        };

        let mut chosen = None;
        for device in devices {
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(device) };
            if let Some((index, _)) = families
                .iter()
                .enumerate()
                .find(|(_, family)| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            {
                chosen = Some((device, index as u32));
                break;
            }
        }

        let Some((physical_device, queue_family_index)) = chosen else {
            unsafe { instance.destroy_instance(None) };
            return None;
        };

        let priorities = [1.0_f32];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&queue_info));
        let device = match unsafe { instance.create_device(physical_device, &device_info, None) } {
            Ok(device) => device,
            Err(_) => {
                unsafe { instance.destroy_instance(None) };
                return None;
            }
        };
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };

        Some(Gpu {
            _entry: entry,
            instance,
            device,
            physical_device,
            queue,
            queue_family_index,
        })
    }

    fn test_frame() -> RenderFrame {
        let mut y = vec![16_u8; 8 * 8];
        for row in 0..4 {
            for col in 0..8 {
                y[row * 8 + col] = 235;
            }
        }

        RenderFrame {
            base: Base::new(),
            pts: MediaTime::ZERO,
            duration: None,
            width: 8,
            height: 8,
            pixel_format: VideoPixelFormat::Yuv420p,
            color_space: ColorSpace::Bt709,
            color_range: ColorRange::Limited,
            color_transfer: ColorTransfer::Sdr,
            hdr_metadata: None,
            sample_aspect_ratio: (1, 1),
            planes: VideoPlanes::Yuv420p {
                y: VideoPlane::from_bytes(y, 8),
                u: VideoPlane::from_bytes(vec![128; 4 * 4], 4),
                v: VideoPlane::from_bytes(vec![128; 4 * 4], 4),
            },
        }
    }

    fn render_offscreen_frame(
        frame: &RenderFrame,
        target_format: vk::Format,
    ) -> Option<Vec<u8>> {
        let gpu = init_gpu()?;
        let device = &gpu.device;
        let instance = &gpu.instance;
        let width = frame.width;
        let height = frame.height;
        let extent = vk::Extent2D { width, height };

        let target = match create_plane_image(
            instance,
            device,
            gpu.physical_device,
            target_format,
            extent,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        ) {
            Ok(target) => target,
            Err(err) => {
                eprintln!("skipping GPU render: cannot create render target: {err}");
                return None;
            }
        };

        let render_pass =
            create_render_pass(device, target_format, vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .expect("render pass");
        let framebuffer = unsafe {
            device.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(render_pass)
                    .attachments(std::slice::from_ref(&target.view))
                    .width(width)
                    .height(height)
                    .layers(1),
                None,
            )
        }
        .expect("framebuffer");

        let descriptor_set_layout = create_descriptor_set_layout(device).expect("descriptor layout");
        let sampler = create_present_sampler(device, ScalingMode::Nearest).expect("sampler");
        let pipeline_layout =
            create_present_pipeline_layout(device, descriptor_set_layout).expect("pipeline layout");
        let pipeline = create_graphics_pipeline(device, render_pass, pipeline_layout)
            .expect("graphics pipeline");

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(3),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLER)
                .descriptor_count(1),
        ];
        let descriptor_pool = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .pool_sizes(&pool_sizes)
                    .max_sets(1),
                None,
            )
        }
        .expect("descriptor pool");
        let layouts = [descriptor_set_layout];
        let descriptor_set = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(descriptor_pool)
                    .set_layouts(&layouts),
            )
        }
        .expect("descriptor set")[0];

        let (uploads, staging_bytes) = build_plane_uploads(frame).expect("uploads");

        let mut planes = Vec::new();
        for upload in &uploads {
            planes.push(
                create_plane_image(
                    instance,
                    device,
                    gpu.physical_device,
                    upload.format,
                    upload.extent,
                    vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                )
                .expect("plane image"),
            );
        }

        let y_info = [vk::DescriptorImageInfo::default()
            .image_view(planes[0].view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let u_info = [vk::DescriptorImageInfo::default()
            .image_view(planes[1].view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let v_info = [vk::DescriptorImageInfo::default()
            .image_view(planes[2].view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let sampler_info = [vk::DescriptorImageInfo::default().sampler(sampler)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .image_info(&y_info),
            vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .image_info(&u_info),
            vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .image_info(&v_info),
            vk::WriteDescriptorSet::default()
                .dst_set(descriptor_set)
                .dst_binding(3)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .descriptor_count(1)
                .image_info(&sampler_info),
        ];
        unsafe { device.update_descriptor_sets(&writes, &[]) };

        let (staging_buffer, _staging_memory, staging_mapped, _) = create_staging_buffer(
            instance,
            device,
            gpu.physical_device,
            staging_bytes.max(1024),
        )
        .expect("staging buffer");
        for upload in &uploads {
            let base = staging_mapped as usize + upload.staging_offset as usize;
            for row in 0..upload.rows as usize {
                unsafe {
                    ptr::copy_nonoverlapping(
                        upload.src.as_ptr().add(row * upload.stride),
                        (base + row * upload.row_bytes) as *mut u8,
                        upload.row_bytes,
                    );
                }
            }
        }

        let readback_size = (width * height * 4) as vk::DeviceSize;
        let readback_buffer = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(readback_size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }
        .expect("readback buffer");
        let readback_requirements = unsafe { device.get_buffer_memory_requirements(readback_buffer) };
        let readback_memory_type = find_memory_type(
            instance,
            gpu.physical_device,
            readback_requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .expect("readback memory type");
        let readback_memory = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(readback_requirements.size)
                    .memory_type_index(readback_memory_type),
                None,
            )
        }
        .expect("readback memory");
        unsafe { device.bind_buffer_memory(readback_buffer, readback_memory, 0) }
            .expect("bind readback");
        let readback_mapped = unsafe {
            device.map_memory(readback_memory, 0, readback_size, vk::MemoryMapFlags::empty())
        }
        .expect("map readback") as *const u8;

        let command_pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.queue_family_index)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .expect("command pool");
        let command_buffer = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .expect("command buffer")[0];

        unsafe {
            device
                .begin_command_buffer(
                    command_buffer,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .expect("begin");

            let to_transfer: Vec<vk::ImageMemoryBarrier> = planes
                .iter()
                .map(|plane| {
                    vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(plane.image)
                        .subresource_range(color_subresource_range())
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                })
                .collect();
            device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_transfer,
            );

            for (plane, upload) in planes.iter().zip(&uploads) {
                let region = vk::BufferImageCopy::default()
                    .buffer_offset(upload.staging_offset)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D {
                        width: upload.extent.width,
                        height: upload.extent.height,
                        depth: 1,
                    });
                device.cmd_copy_buffer_to_image(
                    command_buffer,
                    staging_buffer,
                    plane.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            }

            let to_shader: Vec<vk::ImageMemoryBarrier> = planes
                .iter()
                .map(|plane| {
                    vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(plane.image)
                        .subresource_range(color_subresource_range())
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::SHADER_READ)
                })
                .collect();
            device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_shader,
            );

            let clear = vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            };
            let render_pass_info = vk::RenderPassBeginInfo::default()
                .render_pass(render_pass)
                .framebuffer(framebuffer)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent,
                })
                .clear_values(std::slice::from_ref(&clear));
            device.cmd_begin_render_pass(
                command_buffer,
                &render_pass_info,
                vk::SubpassContents::INLINE,
            );
            device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline,
            );
            device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline_layout,
                0,
                &[descriptor_set],
                &[],
            );
            let params = present_params(
                frame,
                ToneMappingMode::Bt2390,
                is_srgb_format(target_format),
            );
            let param_bytes = std::slice::from_raw_parts(
                (&params as *const PresentParams).cast::<u8>(),
                PRESENT_PARAMS_SIZE as usize,
            );
            device.cmd_push_constants(
                command_buffer,
                pipeline_layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                param_bytes,
            );
            let viewport = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            device.cmd_set_viewport(command_buffer, 0, &[viewport]);
            device.cmd_set_scissor(
                command_buffer,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent,
                }],
            );
            device.cmd_draw(command_buffer, 3, 1, 0, 0);
            device.cmd_end_render_pass(command_buffer);

            let copy = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                });
            device.cmd_copy_image_to_buffer(
                command_buffer,
                target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                readback_buffer,
                &[copy],
            );

            device.end_command_buffer(command_buffer).expect("end");
            device
                .queue_submit(
                    gpu.queue,
                    &[vk::SubmitInfo::default().command_buffers(&[command_buffer])],
                    vk::Fence::null(),
                )
                .expect("submit");
            device.device_wait_idle().expect("wait idle");
        }

        let bytes = unsafe { std::slice::from_raw_parts(readback_mapped, readback_size as usize) };
        Some(bytes.to_vec())
    }

    fn pixel(bytes: &[u8], width: u32, x: usize, y: usize) -> (u8, u8, u8) {
        let index = (y * width as usize + x) * 4;
        (bytes[index + 2], bytes[index + 1], bytes[index])
    }

    #[test]
    fn gpu_yuv_sampling_renders_upright() {
        let Some(bytes) = render_offscreen_frame(&test_frame(), vk::Format::B8G8R8A8_UNORM)
        else {
            eprintln!("skipping GPU test: no Vulkan device available");
            return;
        };

        let top = pixel(&bytes, 8, 2, 1);
        let bottom = pixel(&bytes, 8, 2, 6);
        assert!(
            top.0 > 200 && top.1 > 200 && top.2 > 200,
            "top half should be near white, got {top:?}"
        );
        assert!(
            bottom.0 < 40 && bottom.1 < 40 && bottom.2 < 40,
            "bottom half should be near black, got {bottom:?}"
        );
    }

    #[test]
    fn gpu_srgb_target_matches_unorm_output() {
        let frame = gray_frame(128);
        let Some(unorm) = render_offscreen_frame(&frame, vk::Format::B8G8R8A8_UNORM) else {
            eprintln!("skipping GPU test: no Vulkan device available");
            return;
        };
        let Some(srgb) = render_offscreen_frame(&frame, vk::Format::B8G8R8A8_SRGB) else {
            eprintln!("skipping GPU test: no Vulkan device available");
            return;
        };

        let unorm_pixel = pixel(&unorm, 8, 3, 3);
        let srgb_pixel = pixel(&srgb, 8, 3, 3);
        // Without linear-output handling the SRGB target would encode twice and
        // land far brighter than the UNORM path.
        for (unorm_channel, srgb_channel) in [
            (unorm_pixel.0, srgb_pixel.0),
            (unorm_pixel.1, srgb_pixel.1),
            (unorm_pixel.2, srgb_pixel.2),
        ] {
            assert!(
                unorm_channel.abs_diff(srgb_channel) <= 2,
                "SRGB target diverged from UNORM: unorm={unorm_pixel:?} srgb={srgb_pixel:?}"
            );
        }
        assert!(
            (60..=200).contains(&unorm_pixel.0),
            "mid-gray should not be white: {unorm_pixel:?}"
        );
    }

    fn gray_frame(y_value: u8) -> RenderFrame {
        RenderFrame {
            base: Base::new(),
            pts: MediaTime::ZERO,
            duration: None,
            width: 8,
            height: 8,
            pixel_format: VideoPixelFormat::Yuv420p,
            color_space: ColorSpace::Bt709,
            color_range: ColorRange::Limited,
            color_transfer: ColorTransfer::Sdr,
            hdr_metadata: None,
            sample_aspect_ratio: (1, 1),
            planes: VideoPlanes::Yuv420p {
                y: VideoPlane::from_bytes(vec![y_value; 8 * 8], 8),
                u: VideoPlane::from_bytes(vec![128; 4 * 4], 4),
                v: VideoPlane::from_bytes(vec![128; 4 * 4], 4),
            },
        }
    }

    fn hdr_gray_frame(y_value: u8, hdr_metadata: Option<HdrMetadata>) -> RenderFrame {
        RenderFrame {
            base: Base::new(),
            pts: MediaTime::ZERO,
            duration: None,
            width: 8,
            height: 8,
            pixel_format: VideoPixelFormat::Yuv420p,
            color_space: ColorSpace::Bt2020,
            color_range: ColorRange::Limited,
            color_transfer: ColorTransfer::Hdr10,
            hdr_metadata,
            sample_aspect_ratio: (1, 1),
            planes: VideoPlanes::Yuv420p {
                y: VideoPlane::from_bytes(vec![y_value; 8 * 8], 8),
                u: VideoPlane::from_bytes(vec![128; 4 * 4], 4),
                v: VideoPlane::from_bytes(vec![128; 4 * 4], 4),
            },
        }
    }

    #[test]
    fn gpu_hdr_source_peak_reaches_shader() {
        let baseline = hdr_gray_frame(128, None);
        let declared = hdr_gray_frame(
            128,
            Some(HdrMetadata {
                max_cll: Some(4000.0),
                ..HdrMetadata::default()
            }),
        );

        let Some(default_peak) = render_offscreen_frame(&baseline, vk::Format::B8G8R8A8_UNORM)
        else {
            eprintln!("skipping GPU test: no Vulkan device available");
            return;
        };
        let Some(declared_peak) = render_offscreen_frame(&declared, vk::Format::B8G8R8A8_UNORM)
        else {
            eprintln!("skipping GPU test: no Vulkan device available");
            return;
        };

        let default_pixel = pixel(&default_peak, 8, 3, 3);
        let declared_pixel = pixel(&declared_peak, 8, 3, 3);
        // PQ decoding is peak-independent, so both runs feed the shader the
        // same absolute luma; the declared 4000-nit MaxCLL must compress it
        // measurably darker than the 1000-nit fallback.
        assert!(
            declared_pixel.0 + 8 < default_pixel.0,
            "declared peak should tone-map mid-gray darker: default={default_pixel:?} declared={declared_pixel:?}"
        );
        assert_eq!(declared_pixel.1, declared_pixel.0, "gray stays neutral");
        assert_eq!(declared_pixel.2, declared_pixel.0, "gray stays neutral");
    }
}
