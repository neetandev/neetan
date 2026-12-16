//! Primary SDL3 rendering backend built on the SDL3 GPU API.

use common::{Context, OptionContext, error, info};
use gui::Instance;
use sdl3::{
    gpu::{
        ColorTargetDescriptor, GpuCopyPass, GpuGraphicsPipeline, RawWindow, SDL_FColor,
        SDL_GPU_LOADOP_CLEAR, SDL_GPU_STOREOP_STORE, SDL_GPUSwapchainComposition, TextureRegion,
        TextureSamplerBinding, TextureTransferInfo,
    },
    info::version as sdl_version,
    video::Window,
};

use crate::{
    DisplayAspectMode, Error, GraphicsEngine, Overlay, PC98_NATIVE_HEIGHT, PC98_NATIVE_WIDTH,
    RenderInstructions, Result, Scaling,
    access_lights::{AccessLights, LIGHT_COUNT, lit_lights, place_access_lights},
    device::{DeviceResources, create as create_device_resources},
    fitted_destination, native_target_size,
    overlay::{OverlayRenderer, light_instance},
    pipeline,
    pipeline::{PresentUniforms, ScaleMode},
};

/// SDL3 GPU API rendering backend.
pub struct ModernSdlGpuBackend {
    aspect_mode: DisplayAspectMode,
    large_native_target: bool,
    scaling: Scaling,
    state: Option<RenderState>,
}

struct FrameSource<'a> {
    framebuffer: &'a [u8],
    width: u32,
    height: u32,
    source_size: [f32; 2],
    crt: bool,
    composite: bool,
    composite_phase: u32,
    access_lights: AccessLights,
}

/// Resources owned only between `on_resume` and `on_destroy_surface`.
struct RenderState {
    pipeline: GpuGraphicsPipeline,
    /// The overlay resources. `None` after a failure, and the overlay stays
    /// off until the surface is created again. They drop before the device.
    overlay: Option<OverlayRenderer>,
    resources: DeviceResources,
    swapchain_is_srgb: bool,
    /// Raw pointer to the `SDL_Window` claimed by `resources.device`. The
    /// application owns the window and guarantees it outlives this state.
    window_ptr: *mut RawWindow,
}

impl Drop for RenderState {
    fn drop(&mut self) {
        // Safety: `window_ptr` was the pointer claimed in `on_resume`, and the
        // application guarantees the window outlives this state. The device
        // is still alive at this point (it drops last among the fields).
        unsafe {
            self.resources.device.release_window_raw(self.window_ptr);
        }
    }
}

impl ModernSdlGpuBackend {
    /// Creates a new SDL3 GPU API backend.
    ///
    /// Fails if the linked SDL3 library is older than 3.2.0, since the GPU
    /// API was only introduced with 3.2.0.
    pub fn new(aspect_mode: DisplayAspectMode, large_native_target: bool) -> Result<Self> {
        let (major, minor, patch) = sdl_version();
        if (major, minor) < (3, 2) {
            return Err(Error::Message(common::StringError(format!(
                "SDL3 {major}.{minor}.{patch} detected (< 3.2); GPU API not available"
            ))));
        }

        Ok(Self {
            aspect_mode,
            large_native_target,
            scaling: Scaling::Pixelart,
            state: None,
        })
    }
}

fn scale_mode_for(scaling: Scaling, crt: bool, composite: bool) -> ScaleMode {
    if crt {
        return if composite {
            ScaleMode::CrtComposite
        } else {
            ScaleMode::Crt
        };
    }
    match scaling {
        Scaling::Nearest => ScaleMode::Nearest,
        Scaling::Bilinear => ScaleMode::Bilinear,
        Scaling::Pixelart => ScaleMode::Pixelart,
    }
}

impl GraphicsEngine for ModernSdlGpuBackend {
    fn on_resume(&mut self, window: &mut Window, vsync_enabled: bool) -> Result<()> {
        if self.state.is_some() {
            return Ok(());
        }

        let resources = create_device_resources(window, vsync_enabled, self.large_native_target)?;
        let pipeline = pipeline::build(&resources.device, resources.swapchain_format)?;
        let swapchain_is_srgb =
            resources.swapchain_composition == SDL_GPUSwapchainComposition::SDR_LINEAR;
        let overlay = match OverlayRenderer::new(
            &resources.device,
            resources.swapchain_format,
            !swapchain_is_srgb,
        ) {
            Ok(renderer) => Some(renderer),
            Err(error) => {
                error!("Overlay disabled: {error:#}");
                None
            }
        };

        info!("SDL3 GPU API backend initialized");

        self.state = Some(RenderState {
            resources,
            pipeline,
            overlay,
            swapchain_is_srgb,
            window_ptr: window.raw(),
        });

        Ok(())
    }

    fn on_destroy_surface(&mut self) {
        // RenderState's Drop impl handles window release and resource teardown
        // in the correct order; assigning None fires it.
        self.state = None;
    }

    fn render_frame(
        &mut self,
        window: &Window,
        render_instructions: Option<&RenderInstructions>,
        overlay: Option<Overlay<'_>>,
    ) -> Result<bool> {
        let frame_source = render_instructions
            .map(|instructions| self.frame_source(instructions))
            .transpose()?;
        let state = self
            .state
            .as_mut()
            .context("SDL3 GPU API backend not initialized")?;

        let mut command_buffer = state
            .resources
            .device
            .acquire_command_buffer()
            .context("SDL_AcquireGPUCommandBuffer failed")?;

        let acquired = command_buffer
            .wait_and_acquire_swapchain_texture(window)
            .context("SDL_WaitAndAcquireGPUSwapchainTexture failed")?;

        let swapchain_texture = match acquired {
            Some(value) => value,
            None => {
                // Window is not currently presentable (e.g. minimized).
                // Still submit the empty command buffer per SDL3 contract.
                command_buffer
                    .submit()
                    .context("SDL_SubmitGPUCommandBuffer (no swapchain) failed")?;
                return Ok(true);
            }
        };

        let output_width = swapchain_texture.width();
        let output_height = swapchain_texture.height();
        if output_width == 0 || output_height == 0 {
            command_buffer
                .submit()
                .context("SDL_SubmitGPUCommandBuffer (zero size) failed")?;
            return Ok(true);
        }
        let stale = (output_width, output_height) != window.size_in_pixels();

        let source_size = frame_source.as_ref().map_or(
            self.aspect_mode
                .source_size(PC98_NATIVE_WIDTH, PC98_NATIVE_HEIGHT),
            |source| source.source_size,
        );
        let source_used_size = frame_source.as_ref().map_or(
            [PC98_NATIVE_WIDTH as f32, PC98_NATIVE_HEIGHT as f32],
            |source| [source.width as f32, source.height as f32],
        );
        let crt_enabled = frame_source.as_ref().is_some_and(|source| source.crt);
        let composite_enabled = frame_source.as_ref().is_some_and(|source| source.composite);
        let composite_phase = frame_source
            .as_ref()
            .map_or(0, |source| source.composite_phase);

        let mut light_instances = [Instance::default(); LIGHT_COUNT];
        let mut light_count = 0;
        if let Some(source) = frame_source.as_ref()
            && !source.access_lights.is_dark()
        {
            let aspect_ratio = f64::from(source.source_size[0]) / f64::from(source.source_size[1]);
            let frame = fitted_destination(output_width, output_height, aspect_ratio);
            let layout = place_access_lights(
                output_width,
                output_height,
                frame,
                source.access_lights.scale,
            );
            for light in lit_lights(source.access_lights, layout) {
                light_instances[light_count] = light_instance(light, output_width, output_height);
                light_count += 1;
            }
        }
        let lights = &light_instances[..light_count];

        let overlay_draw = {
            let copy_pass = command_buffer.begin_copy_pass();
            if let Some(source) = frame_source.as_ref()
                && let Err(error) = upload_framebuffer(&state.resources, &copy_pass, source)
            {
                error!("Framebuffer upload failed: {error:#}");
            }
            match &mut state.overlay {
                Some(renderer) if overlay.is_some() || !lights.is_empty() => {
                    match renderer.upload(
                        &state.resources.device,
                        &copy_pass,
                        overlay,
                        lights,
                        output_width,
                        output_height,
                    ) {
                        Ok(draw) => draw,
                        Err(error) if overlay.is_none() => {
                            error!("Access lights skipped: {error:#}");
                            None
                        }
                        Err(error) => {
                            error!("Overlay disabled: {error:#}");
                            state.overlay = None;
                            None
                        }
                    }
                }
                _ => None,
            }
        };

        let (max_width, max_height) = native_target_size(self.large_native_target);
        let scale_mode = scale_mode_for(self.scaling, crt_enabled, composite_enabled);
        let uniforms = PresentUniforms::new(
            (output_width, output_height),
            source_size,
            source_used_size,
            [max_width as f32, max_height as f32],
            scale_mode,
            state.swapchain_is_srgb,
            composite_phase,
        );
        // Pushed uniform data applies to the draws that follow until the next push to the
        // same slot. The overlay pushes its own data to fragment slot 0 after the present draw.
        command_buffer.push_fragment_uniform_data(0, uniforms.as_bytes());

        let color_target = ColorTargetDescriptor {
            texture: &swapchain_texture,
            clear_color: SDL_FColor {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            load_op: SDL_GPU_LOADOP_CLEAR,
            store_op: SDL_GPU_STOREOP_STORE,
        };

        {
            let render_pass = command_buffer.begin_render_pass(&color_target);
            if frame_source.is_some() {
                render_pass.bind_graphics_pipeline(&state.pipeline);
                let bindings = [
                    TextureSamplerBinding {
                        texture: &state.resources.native_target,
                        sampler: &state.resources.nearest_sampler,
                    },
                    TextureSamplerBinding {
                        texture: &state.resources.native_target,
                        sampler: &state.resources.linear_sampler,
                    },
                ];
                render_pass.bind_fragment_samplers(0, &bindings);
                render_pass.draw_primitives(3, 1, 0, 0);
            }

            if let (Some(draw), Some(renderer)) = (&overlay_draw, &state.overlay) {
                renderer.draw(&render_pass, draw);
            }
        }

        command_buffer
            .submit()
            .context("SDL_SubmitGPUCommandBuffer failed")?;

        Ok(stale)
    }

    fn set_scaling(&mut self, scaling: Scaling) {
        self.scaling = scaling;
    }

    fn set_display_aspect_mode(&mut self, aspect_mode: DisplayAspectMode) {
        self.aspect_mode = aspect_mode;
    }

    fn set_large_native_target(&mut self, large_native_target: bool) -> Result<()> {
        if large_native_target == self.large_native_target {
            return Ok(());
        }
        if let Some(state) = self.state.as_mut() {
            state.resources.rebuild_native_target(large_native_target)?;
        }
        self.large_native_target = large_native_target;
        let (width, height) = native_target_size(large_native_target);
        info!("Native target set to {width}x{height}");
        Ok(())
    }
}

impl ModernSdlGpuBackend {
    fn frame_source<'a>(&self, instructions: &'a RenderInstructions) -> Result<FrameSource<'a>> {
        let width = instructions.width.max(1);
        let height = instructions.height.max(1);
        let (max_width, max_height) = native_target_size(self.large_native_target);
        if width > max_width || height > max_height {
            return Err(Error::Message(common::StringError(format!(
                "Frame {width}x{height} exceeds backend target {max_width}x{max_height}"
            ))));
        }
        let source_size = self.aspect_mode.source_size(width, height);
        Ok(FrameSource {
            framebuffer: instructions.framebuffer,
            width,
            height,
            source_size,
            crt: instructions.crt,
            composite: instructions.composite,
            composite_phase: instructions.composite_phase,
            access_lights: instructions.access_lights,
        })
    }
}

fn upload_framebuffer(
    resources: &DeviceResources,
    copy_pass: &GpuCopyPass<'_>,
    source_frame: &FrameSource,
) -> Result<()> {
    let expected_bytes = (source_frame.width * source_frame.height * 4) as usize;
    assert!(source_frame.framebuffer.len() >= expected_bytes);

    // Map the staging buffer, copy framebuffer bytes, unmap.
    let ptr = resources
        .device
        .map_transfer_buffer(&resources.transfer_buffer, true)
        .context("SDL_MapGPUTransferBuffer failed")?;
    // Safety: ptr points to at least expected_bytes of writable memory inside
    // a transfer buffer sized for the largest configured target; framebuffer
    // slice covers at least expected_bytes from its start.
    unsafe {
        std::ptr::copy_nonoverlapping(source_frame.framebuffer.as_ptr(), ptr, expected_bytes);
    }
    resources
        .device
        .unmap_transfer_buffer(&resources.transfer_buffer);

    let source = TextureTransferInfo {
        transfer_buffer: &resources.transfer_buffer,
        offset: 0,
        pixels_per_row: source_frame.width,
        rows_per_layer: source_frame.height,
    };
    let destination = TextureRegion {
        texture: &resources.native_target,
        mip_level: 0,
        layer: 0,
        x: 0,
        y: 0,
        z: 0,
        w: source_frame.width,
        h: source_frame.height,
        d: 1,
    };

    copy_pass.upload_to_texture(&source, &destination, false);
    Ok(())
}
