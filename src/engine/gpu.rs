//! Кадр с видеокарты в RGB-картинку, которую композитор читает прямо из видеопамяти.

use std::os::fd::{FromRawFd as _, OwnedFd};
use std::sync::Arc;

use anyhow::{Context as _, ensure};
use ash::vk::{self, TaggedStructure as _};
use ash::{ext, khr};
use rpv_vkvideo::{DeviceContext, GpuFrame};

use super::color;

const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
/// Тот же порядок байтов в терминах Wayland: `XBGR8888`.
pub const FOURCC: u32 = u32::from_le_bytes(*b"XB24");
const TIMEOUT: u64 = 2_000_000_000;

#[repr(C)]
struct Push {
    rows: [[f32; 4]; 3],
    crop: [u32; 2],
    size: [u32; 2],
}

pub struct Converter {
    ctx: Arc<DeviceContext>,
    modifiers: Vec<u64>,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

/// Картинка, доступная композитору, и всё, чем её рисуют.
pub struct Output {
    ctx: Arc<DeviceContext>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    commands: vk::CommandPool,
    command: vk::CommandBuffer,
    descriptors: vk::DescriptorPool,
    set: vk::DescriptorSet,
    fence: vk::Fence,
    pub fd: Option<OwnedFd>,
    pub modifier: u64,
    pub offset: u32,
    pub stride: u32,
}

impl Converter {
    /// `offered` — раскладки памяти, которые принимает композитор.
    pub fn new(ctx: Arc<DeviceContext>, offered: &[u64]) -> anyhow::Result<Self> {
        let modifiers = supported(&ctx, offered);
        ensure!(!modifiers.is_empty(), "no shared image layout");
        let mut c = Self {
            ctx,
            modifiers,
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
        };
        let device = &c.ctx.device;
        let binding = |i, kind| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i)
                .descriptor_type(kind)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        };
        let bindings = [
            binding(0, vk::DescriptorType::SAMPLED_IMAGE),
            binding(1, vk::DescriptorType::SAMPLED_IMAGE),
            binding(2, vk::DescriptorType::SAMPLER),
            binding(3, vk::DescriptorType::STORAGE_IMAGE),
        ];
        let code: Vec<u32> = include_bytes!(concat!(env!("OUT_DIR"), "/convert.spv"))
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect();
        unsafe {
            let edge = vk::SamplerAddressMode::CLAMP_TO_EDGE;
            c.sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(edge)
                    .address_mode_v(edge)
                    .address_mode_w(edge),
                None,
            )?;
            c.set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .size(size_of::<Push>() as u32)];
            c.layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&[c.set_layout])
                    .push_constant_ranges(&push),
                None,
            )?;
            let module = device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let info = [vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(c.layout)];
            let made = device.create_compute_pipelines(vk::PipelineCache::null(), &info, None);
            device.destroy_shader_module(module, None);
            c.pipeline = made.map_err(|(_, e)| e)?[0];
        }
        Ok(c)
    }

    pub fn output(&self, (width, height): (u32, u32)) -> anyhow::Result<Output> {
        let ctx = &self.ctx;
        let device = &ctx.device;
        let mut o = Output {
            ctx: ctx.clone(),
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            commands: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            descriptors: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            fence: vk::Fence::null(),
            fd: None,
            modifier: 0,
            offset: 0,
            stride: 0,
        };
        let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        unsafe {
            let mut shared = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
            let mut list = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                .drm_format_modifiers(&self.modifiers);
            o.image = device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(FORMAT)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::STORAGE)
                    .push(&mut shared)
                    .push(&mut list),
                None,
            )?;
            let need = device.get_image_memory_requirements(o.image);
            let types = ctx.instance.get_physical_device_memory_properties(ctx.pdev);
            let fits = |local: bool| {
                types.memory_types[..types.memory_type_count as usize]
                    .iter()
                    .enumerate()
                    .position(|(i, t)| {
                        need.memory_type_bits & (1 << i) != 0
                            && (!local
                                || t.property_flags
                                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL))
                    })
            };
            let kind = fits(true).or_else(|| fits(false)).context("memory type")?;
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(handle);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(o.image);
            o.memory = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(need.size)
                    .memory_type_index(kind as u32)
                    .push(&mut export)
                    .push(&mut dedicated),
                None,
            )?;
            device.bind_image_memory(o.image, o.memory, 0)?;

            let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
            ext::image_drm_format_modifier::Device::load(&ctx.instance, device)
                .get_image_drm_format_modifier_properties(o.image, &mut chosen)?;
            o.modifier = chosen.drm_format_modifier;
            let plane = device.get_image_subresource_layout(
                o.image,
                vk::ImageSubresource::default()
                    .aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
            );
            (o.offset, o.stride) = (plane.offset as u32, plane.row_pitch as u32);
            let fd = khr::external_memory_fd::Device::load(&ctx.instance, device).get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(o.memory)
                    .handle_type(handle),
            )?;
            o.fd = Some(OwnedFd::from_raw_fd(fd));

            o.view = device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(o.image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(FORMAT)
                    .subresource_range(RANGE),
                None,
            )?;
            o.commands = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                    .queue_family_index(ctx.compute_family),
                None,
            )?;
            o.command = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(o.commands)
                    .command_buffer_count(1),
            )?[0];
            let size = |ty, n| vk::DescriptorPoolSize {
                ty,
                descriptor_count: n,
            };
            let sizes = [
                size(vk::DescriptorType::SAMPLED_IMAGE, 2),
                size(vk::DescriptorType::SAMPLER, 1),
                size(vk::DescriptorType::STORAGE_IMAGE, 1),
            ];
            o.descriptors = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            o.set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(o.descriptors)
                    .set_layouts(&[self.set_layout]),
            )?[0];
            o.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
        }
        Ok(o)
    }

    /// Рисует кадр и ждёт готовности: композитор получает уже законченную картинку.
    pub fn draw(&self, frame: &GpuFrame, output: &Output) -> anyhow::Result<()> {
        let device = &self.ctx.device;
        let ten = frame.format != vk::Format::G8_B8R8_2PLANE_420_UNORM;
        let mut rows = color::rows(frame.color, frame.height, if ten { 10 } else { 8 });
        if ten {
            // Десять бит лежат в старших битах 16-битного числа.
            let scale = 65535.0 / (1023.0 * 64.0);
            rows.iter_mut()
                .for_each(|r| r[..3].iter_mut().for_each(|v| *v *= scale));
        }
        let push = Push {
            rows,
            crop: frame.crop,
            size: [frame.width, frame.height],
        };
        let bytes = unsafe {
            std::slice::from_raw_parts((&raw const push).cast::<u8>(), size_of::<Push>())
        };
        let image = |view, layout| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(layout)]
        };
        let general = vk::ImageLayout::GENERAL;
        let (luma, chroma, out) = (
            image(frame.luma, general),
            image(frame.chroma, general),
            image(output.view, general),
        );
        let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
        let write = |i, kind, info| {
            vk::WriteDescriptorSet::default()
                .dst_set(output.set)
                .dst_binding(i)
                .descriptor_type(kind)
                .image_info(info)
        };
        let writes = [
            write(0, vk::DescriptorType::SAMPLED_IMAGE, &luma),
            write(1, vk::DescriptorType::SAMPLED_IMAGE, &chroma),
            write(2, vk::DescriptorType::SAMPLER, &sampler),
            write(3, vk::DescriptorType::STORAGE_IMAGE, &out),
        ];
        let barrier = vk::ImageMemoryBarrier2::default()
            .image(output.image)
            .subresource_range(RANGE);
        let begin = [barrier
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(general)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)];
        // Отдаём картинку за пределы нашего Vulkan.
        let end = [barrier
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .old_layout(general)
            .new_layout(general)
            .src_queue_family_index(self.ctx.compute_family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)];
        let cmd = output.command;
        let queue = self.ctx.compute_queue;
        unsafe {
            device.update_descriptor_sets(&writes, &[]);
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&begin),
            );
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.layout,
                0,
                &[output.set],
                &[],
            );
            device.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
            device.cmd_dispatch(cmd, frame.width.div_ceil(8), frame.height.div_ceil(8), 1);
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&end),
            );
            device.end_command_buffer(cmd)?;
            let waits = [vk::SemaphoreSubmitInfo::default()
                .semaphore(frame.ready.0)
                .value(frame.ready.1)
                .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)];
            let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
            let submit = [vk::SubmitInfo2::default()
                .wait_semaphore_infos(&waits)
                .command_buffer_infos(&commands)];
            device.reset_fences(&[output.fence])?;
            {
                let _lock = self.ctx.lock_queue(queue);
                device.queue_submit2(queue, &submit, output.fence)?;
            }
            device.wait_for_fences(&[output.fence], true, TIMEOUT)?;
        }
        Ok(())
    }
}

const RANGE: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

/// Раскладки, в которые видеокарта умеет писать, а композитор — читать.
fn supported(ctx: &DeviceContext, offered: &[u64]) -> Vec<u64> {
    let query = |list: &mut vk::DrmFormatModifierPropertiesListEXT<'_>| unsafe {
        let mut p = vk::FormatProperties2::default().push(list);
        ctx.instance
            .get_physical_device_format_properties2(ctx.pdev, FORMAT, &mut p);
    };
    let mut count = vk::DrmFormatModifierPropertiesListEXT::default();
    query(&mut count);
    let n = count.drm_format_modifier_count as usize;
    let mut found = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut found);
    query(&mut list);
    found
        .iter()
        .filter(|m| {
            m.drm_format_modifier_plane_count == 1
                && m.drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
                && offered.contains(&m.drm_format_modifier)
        })
        .map(|m| m.drm_format_modifier)
        .collect()
}

impl Drop for Converter {
    fn drop(&mut self) {
        let device = &self.ctx.device;
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let device = &self.ctx.device;
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_descriptor_pool(self.descriptors, None);
            device.destroy_command_pool(self.commands, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}
