use std::{ffi::CStr, ptr};

use ash::{Device, Entry, Instance, vk};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    error::{EngineError, Result},
    renderer::RenderFrame,
};

use super::convert::{ChannelOrder, RgbaConfig, RgbaConverter};

/// Frame scaling filter used during CPU RGBA conversion.
///
/// Re-exported from the feature-independent [`super::convert`] module.
pub use super::convert::ScalingMode;

#[derive(Debug, Clone, Copy)]
pub struct VulkanPresentConfig {
    pub vsync: bool,
    pub clear_color: [u8; 4],
    pub scaling: ScalingMode,
}

impl Default for VulkanPresentConfig {
    fn default() -> Self {
        Self {
            vsync: true,
            clear_color: [0, 0, 0, 255],
            scaling: ScalingMode::default(),
        }
    }
}

struct SwapchainResources {
    swapchain: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
}

pub struct VulkanPresentRenderer {
    _entry: Entry,
    instance: Instance,
    surface_loader: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    physical_device: vk::PhysicalDevice,
    device: Device,
    queue: vk::Queue,
    swapchain_loader: ash::khr::swapchain::Device,
    swapchain: vk::SwapchainKHR,
    swapchain_format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    staging_buffer: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    staging_mapped: *mut u8,
    staging_size: vk::DeviceSize,
    image_available: vk::Semaphore,
    render_finished: Vec<vk::Semaphore>,
    in_flight_fence: vk::Fence,
    config: VulkanPresentConfig,
    converter: RgbaConverter,
    presented_frames: u64,
}

fn channel_order_for(format: vk::Format) -> ChannelOrder {
    match format {
        vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => ChannelOrder::Rgba,
        _ => ChannelOrder::Bgra,
    }
}

/// Per-destination-column sampling positions for bilinear filtering:
/// luma `(x0, wx)` and chroma `(cx0, cwx)` with fractional weights in
/// `[0, 255]`.

impl VulkanPresentRenderer {
    /// Creates a Vulkan swapchain presenter bound to `window` (Win32 only).
    ///
    /// The renderer performs CPU YUV420p/NV12 -> RGBA conversion with
    /// aspect-preserving letterboxing, then presents through a swapchain
    /// copy. All Vulkan calls happen on the calling thread; keep the window
    /// alive as long as the renderer.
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

        let app_name = CStr::from_bytes_with_nul(b"media_playback_engine\0")
            .expect("static application name is valid");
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
        let surface = match unsafe {
            win32_surface_loader.create_win32_surface(&surface_info, None)
        } {
            Ok(surface) => surface,
            Err(err) => {
                unsafe { instance.destroy_instance(None) };
                return Err(vk_error("create Win32 Vulkan surface", err));
            }
        };

        let (physical_device, queue_family_index) =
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

        let priorities = [1.0_f32];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities);
        let device_extension_names = [ash::khr::swapchain::NAME.as_ptr()];
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&queue_info))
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
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };
        let swapchain_loader = ash::khr::swapchain::Device::new(&instance, &device);

        let requested_extent = vk::Extent2D {
            width: 1280,
            height: 720,
        };
        let resources = match create_swapchain(
            &surface_loader,
            &swapchain_loader,
            physical_device,
            surface,
            vk::SwapchainKHR::null(),
            requested_extent,
            config.vsync,
        ) {
            Ok(resources) => resources,
            Err(err) => {
                unsafe {
                    device.destroy_device(None);
                    surface_loader.destroy_surface(surface, None);
                    instance.destroy_instance(None);
                }
                return Err(err);
            }
        };

        let command_pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { device.create_command_pool(&command_pool_info, None) }
            .map_err(|err| vk_error("create command pool", err))?;
        let command_buffer_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffers = unsafe { device.allocate_command_buffers(&command_buffer_info) }
            .map_err(|err| vk_error("allocate command buffer", err))?;
        let command_buffer = command_buffers[0];

        let semaphore_info = vk::SemaphoreCreateInfo::default();
        let image_available = unsafe { device.create_semaphore(&semaphore_info, None) }
            .map_err(|err| vk_error("create image-available semaphore", err))?;
        let render_finished = resources
            .images
            .iter()
            .map(|_| unsafe { device.create_semaphore(&semaphore_info, None) })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| vk_error("create render-finished semaphores", err))?;

        let fence_info = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        let in_flight_fence = unsafe { device.create_fence(&fence_info, None) }
            .map_err(|err| vk_error("create in-flight fence", err))?;

        let (staging_buffer, staging_memory, staging_mapped, staging_size) =
            create_staging_buffer(&instance, &device, physical_device, resources.extent)?;
        let channel_order = channel_order_for(resources.format);
        let converter = RgbaConverter::new(RgbaConfig {
            width: resources.extent.width,
            height: resources.extent.height,
            clear_color: config.clear_color,
            scaling: config.scaling,
            channel_order,
        })?;

        Ok(Self {
            _entry: entry,
            instance,
            surface_loader,
            surface,
            physical_device,
            device,
            queue,
            swapchain_loader,
            swapchain: resources.swapchain,
            swapchain_format: resources.format,
            extent: resources.extent,
            images: resources.images,
            command_pool,
            command_buffer,
            staging_buffer,
            staging_memory,
            staging_mapped,
            staging_size,
            image_available,
            render_finished,
            in_flight_fence,
            config,
            converter,
            presented_frames: 0,
        })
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
        )?;

        if old_swapchain != vk::SwapchainKHR::null() {
            unsafe { self.swapchain_loader.destroy_swapchain(old_swapchain, None) };
        }

        self.destroy_staging();

        let image_count = resources.images.len();
        self.swapchain = resources.swapchain;
        self.swapchain_format = resources.format;
        self.extent = resources.extent;
        self.images = resources.images;

        for semaphore in self.render_finished.drain(..) {
            unsafe { self.device.destroy_semaphore(semaphore, None) };
        }
        let semaphore_info = vk::SemaphoreCreateInfo::default();
        self.render_finished = (0..image_count)
            .map(|_| unsafe { self.device.create_semaphore(&semaphore_info, None) })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| vk_error("recreate render-finished semaphores", err))?;

        let (staging_buffer, staging_memory, staging_mapped, staging_size) =
            create_staging_buffer(
                &self.instance,
                &self.device,
                self.physical_device,
                self.extent,
            )?;
        self.staging_buffer = staging_buffer;
        self.staging_memory = staging_memory;
        self.staging_mapped = staging_mapped;
        self.staging_size = staging_size;
        self.converter = RgbaConverter::new(RgbaConfig {
            width: self.extent.width,
            height: self.extent.height,
            clear_color: self.config.clear_color,
            scaling: self.config.scaling,
            channel_order: channel_order_for(resources.format),
        })?;

        Ok(())
    }

    pub fn present_frame(&mut self, frame: &RenderFrame) -> Result<()> {
        if frame.width == 0 || frame.height == 0 {
            return Err(backend_error(
                "cannot present a frame with zero dimensions".to_string(),
            ));
        }

        let rgba = self.converter.convert(frame)?;

        if self.staging_mapped.is_null() {
            return Err(backend_error(
                "staging buffer is not mapped for upload".to_string(),
            ));
        }

        let byte_count = rgba.len().min(self.staging_size as usize);
        unsafe {
            ptr::copy_nonoverlapping(
                rgba.as_ptr(),
                self.staging_mapped,
                byte_count,
            );
        }

        unsafe {
            self.device
                .wait_for_fences(&[self.in_flight_fence], true, u64::MAX)
                .map_err(|err| vk_error("wait for previous frame submit", err))?;
            self.device
                .reset_fences(&[self.in_flight_fence])
                .map_err(|err| vk_error("reset in-flight fence", err))?;
        }

        let (image_index, _suboptimal) = match unsafe {
            self.swapchain_loader.acquire_next_image(
                self.swapchain,
                u64::MAX,
                self.image_available,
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

        let image = self.images[image_index as usize];
        let command_buffer = self.command_buffer;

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

        let to_transfer = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(color_subresource_range())
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);

        unsafe {
            self.device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_transfer],
            );

            let region = vk::BufferImageCopy::default()
                .buffer_offset(0)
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
                    width: self.extent.width,
                    height: self.extent.height,
                    depth: 1,
                });

            self.device.cmd_copy_buffer_to_image(
                command_buffer,
                self.staging_buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }

        let to_present = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(color_subresource_range())
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty());

        unsafe {
            self.device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_present],
            );
            self.device
                .end_command_buffer(command_buffer)
                .map_err(|err| vk_error("end command buffer", err))?;
        }

        let wait_semaphores = [self.image_available];
        let wait_stages = [vk::PipelineStageFlags::TRANSFER];
        let signal_semaphores = [self.render_finished[image_index as usize]];
        let command_buffers = [command_buffer];
        let submit_info = vk::SubmitInfo::default()
            .wait_semaphores(&wait_semaphores)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&command_buffers)
            .signal_semaphores(&signal_semaphores);

        unsafe {
            self.device
                .queue_submit(self.queue, &[submit_info], self.in_flight_fence)
                .map_err(|err| vk_error("submit swapchain copy", err))?;
        }

        let swapchains = [self.swapchain];
        let image_indices = [image_index];
        let present_info = vk::PresentInfoKHR::default()
            .wait_semaphores(&signal_semaphores)
            .swapchains(&swapchains)
            .image_indices(&image_indices);

        let present_result = unsafe { self.swapchain_loader.queue_present(self.queue, &present_info) };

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
        Ok(())
    }

    fn destroy_staging(&mut self) {
        unsafe {
            if !self.staging_mapped.is_null() {
                self.device.unmap_memory(self.staging_memory);
                self.staging_mapped = ptr::null_mut();
            }
            if self.staging_buffer != vk::Buffer::null() {
                self.device.destroy_buffer(self.staging_buffer, None);
                self.staging_buffer = vk::Buffer::null();
            }
            if self.staging_memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.staging_memory, None);
                self.staging_memory = vk::DeviceMemory::null();
            }
        }
    }
}

impl Drop for VulkanPresentRenderer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.destroy_staging();

            if self.image_available != vk::Semaphore::null() {
                self.device.destroy_semaphore(self.image_available, None);
            }
            for semaphore in self.render_finished.drain(..) {
                self.device.destroy_semaphore(semaphore, None);
            }
            if self.in_flight_fence != vk::Fence::null() {
                self.device.destroy_fence(self.in_flight_fence, None);
            }
            if self.command_pool != vk::CommandPool::null() {
                self.device.destroy_command_pool(self.command_pool, None);
            }
            if self.swapchain != vk::SwapchainKHR::null() {
                self.swapchain_loader.destroy_swapchain(self.swapchain, None);
            }

            self.device.destroy_device(None);
            self.surface_loader.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

fn pick_physical_device(
    instance: &Instance,
    surface_loader: &ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
) -> Result<(vk::PhysicalDevice, u32)> {
    let devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|err| vk_error("enumerate physical devices", err))?;

    let mut best: Option<(vk::PhysicalDevice, u32, u32)> = None;

    for device in devices {
        if !device_supports_extension(instance, device, ash::khr::swapchain::NAME) {
            continue;
        }

        let properties = unsafe { instance.get_physical_device_properties(device) };
        let queue_families = unsafe { instance.get_physical_device_queue_family_properties(device) };

        for (index, family) in queue_families.iter().enumerate() {
            if !family.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                continue;
            }

            let present_supported = unsafe {
                surface_loader.get_physical_device_surface_support(
                    device,
                    index as u32,
                    surface,
                )
            }
            .unwrap_or(false);

            if !present_supported {
                continue;
            }

            let score = match properties.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => 3,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
                vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
                _ => 0,
            };

            let replace = best
                .map(|(_, _, best_score)| score > best_score)
                .unwrap_or(true);
            if replace {
                best = Some((device, index as u32, score));
            }
            break;
        }
    }

    let Some((device, queue_family_index, _)) = best else {
        return Err(backend_error(
            "no Vulkan device with graphics and present support was found".to_string(),
        ));
    };

    Ok((device, queue_family_index))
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

fn create_swapchain(
    surface_loader: &ash::khr::surface::Instance,
    swapchain_loader: &ash::khr::swapchain::Device,
    physical_device: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
    old_swapchain: vk::SwapchainKHR,
    requested_extent: vk::Extent2D,
    vsync: bool,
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

    let format = choose_surface_format(&formats);
    let present_mode = choose_present_mode(&present_modes, vsync);
    let extent = choose_extent(&capabilities, requested_extent);

    if !capabilities
        .supported_usage_flags
        .contains(vk::ImageUsageFlags::TRANSFER_DST)
    {
        return Err(backend_error(
            "swapchain images do not support TRANSFER_DST usage".to_string(),
        ));
    }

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
        .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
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
    })
}

fn choose_surface_format(formats: &[vk::SurfaceFormatKHR]) -> vk::SurfaceFormatKHR {
    if formats.len() == 1 && formats[0].format == vk::Format::UNDEFINED {
        return vk::SurfaceFormatKHR {
            format: vk::Format::B8G8R8A8_UNORM,
            color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
        };
    }

    let preferred = [
        vk::Format::B8G8R8A8_UNORM,
        vk::Format::R8G8B8A8_UNORM,
        vk::Format::B8G8R8A8_SRGB,
        vk::Format::R8G8B8A8_SRGB,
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

fn choose_composite_alpha(
    supported: vk::CompositeAlphaFlagsKHR,
) -> vk::CompositeAlphaFlagsKHR {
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

fn create_staging_buffer(
    instance: &Instance,
    device: &Device,
    physical_device: vk::PhysicalDevice,
    extent: vk::Extent2D,
) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8, vk::DeviceSize)> {
    let size = u64::from(extent.width)
        .saturating_mul(u64::from(extent.height))
        .saturating_mul(4);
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
        "no host-visible, host-coherent Vulkan memory type available".to_string(),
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