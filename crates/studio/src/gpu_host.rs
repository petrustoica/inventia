#![forbid(unsafe_code)]

use std::sync::Arc;

use inventia_render::{CadViewportRenderer, OrbitCamera};
use winit::dpi::PhysicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

/// Attributes every client window starts from: the title and the logo as window and taskbar
/// icon.
pub fn window_attributes(title: &str) -> WindowAttributes {
    #[allow(unused_mut)]
    let mut attrs = Window::default_attributes().with_title(title).with_window_icon(crate::logo::window_icon());
    #[cfg(windows)]
    {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs = attrs.with_taskbar_icon(crate::logo::taskbar_icon());
    }
    attrs
}

/// One GPU adapter that can present to the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterCandidate {
    pub name: String,
    pub device_type: wgpu::DeviceType,
    pub backend: wgpu::Backend,
}

/// Which candidate [`choose_adapter`] picked. `note` is set when the GPU chosen in Settings
/// could not be used (logged and shown in Settings / the status bar, never silent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterChoice {
    pub index: usize,
    pub note: Option<String>,
}

/// Automatic preference: discrete, then integrated, then virtual / other, software last.
fn automatic_rank(t: wgpu::DeviceType) -> u8 {
    match t {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Other => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

/// Picks the adapter to use. `candidates` are in backend preference order. `wanted`
/// (Settings) names one GPU: the first candidate with exactly that name is used. Without a
/// choice, or when the named GPU is not present, the automatic choice is used (discrete first);
/// a missing named GPU yields a `note` saying so.
pub fn choose_adapter(candidates: &[AdapterCandidate], wanted: Option<&str>) -> Option<AdapterChoice> {
    if let Some(name) = wanted
        && let Some(index) = candidates.iter().position(|c| c.name == name)
    {
        return Some(AdapterChoice { index, note: None });
    }
    let index = (0..candidates.len()).min_by_key(|&i| (automatic_rank(candidates[i].device_type), i))?;
    let note = wanted.map(|name| format!("GPU \"{name}\" was not found; using {}", candidates[index].name));
    Some(AdapterChoice { index, note })
}

/// Distinct adapter names in candidate order (the Settings GPU list).
pub fn adapter_names(candidates: &[AdapterCandidate]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for c in candidates {
        if !names.contains(&c.name) {
            names.push(c.name.clone());
        }
    }
    names
}

pub type GpuHost = GpuWindowContext;

pub struct GpuWindowContext {
    pub window: Arc<Window>,
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub surface_config: wgpu::SurfaceConfiguration,
    pub surface_caps: wgpu::SurfaceCapabilities,
    pub last_egui_repaint_delay: std::time::Duration,
    pub cad_renderer: CadViewportRenderer,
    pub egui_ctx: egui::Context,
    pub egui_state: egui_winit::State,
    pub egui_renderer: egui_wgpu::Renderer,
    pub adapter_name: String,
    pub backend_name: String,
    /// Every GPU that can present to the window, by name (Settings list).
    pub adapter_names: Vec<String>,
    /// Set when the GPU chosen in Settings could not be used.
    pub adapter_note: Option<String>,
}

pub fn select_present_mode(caps: &wgpu::SurfaceCapabilities, vsync: bool) -> wgpu::PresentMode {
    if !vsync {
        // Prioritize Immediate first for lowest latency (0 DWM/FIFO queue lag at 240 Hz),
        // then Mailbox (triple-buffered low-latency fast sync), then AutoNoVsync
        if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::AutoNoVsync) {
            wgpu::PresentMode::AutoNoVsync
        } else {
            caps.present_modes[0]
        }
    } else {
        // Prioritize Mailbox if available (low-latency tear-free fast sync on DX12/Vulkan), then Fifo
        if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes[0]
        }
    }
}

pub fn choose_surface_config_from_caps(
    caps: &wgpu::SurfaceCapabilities,
    width: u32,
    height: u32,
    vsync: bool,
) -> wgpu::SurfaceConfiguration {
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| {
            matches!(
                f,
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
            )
        })
        .or_else(|| {
            caps.formats
                .iter()
                .copied()
                .find(wgpu::TextureFormat::is_srgb)
        })
        .unwrap_or(caps.formats[0]);
    let present_mode = select_present_mode(caps, vsync);
    let alpha_mode = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
        wgpu::CompositeAlphaMode::Opaque
    } else {
        caps.alpha_modes[0]
    };
    wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        width: width.max(1),
        height: height.max(1),
        present_mode,
        alpha_mode,
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    }
}

fn choose_surface_config(
    surface: &wgpu::Surface,
    adapter: &wgpu::Adapter,
    width: u32,
    height: u32,
    vsync: bool,
) -> wgpu::SurfaceConfiguration {
    let caps = surface.get_capabilities(adapter);
    choose_surface_config_from_caps(&caps, width, height, vsync)
}

#[allow(clippy::too_many_arguments)]
fn render_egui_pass(
    ctx: &egui::Context,
    state: &mut egui_winit::State,
    renderer: &mut egui_wgpu::Renderer,
    window: &Window,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    width: u32,
    height: u32,
    clear: Option<wgpu::Color>,
    run_ui: impl FnMut(&egui::Context),
) -> std::time::Duration {
    let raw = state.take_egui_input(window);
    let out = ctx.run(raw, run_ui);
    let repaint_delay = out
        .viewport_output
        .values()
        .map(|v| v.repaint_delay)
        .min()
        .unwrap_or(std::time::Duration::from_secs(5));
    // The browser build of `egui-winit` has no clipboard of its own.
    #[cfg(target_arch = "wasm32")]
    for command in &out.platform_output.commands {
        if let egui::OutputCommand::CopyText(text) = command {
            crate::platform::write_clipboard(text);
        }
    }
    state.handle_platform_output(window, out.platform_output);
    let desc = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [width, height],
        pixels_per_point: out.pixels_per_point,
    };
    let jobs = ctx.tessellate(out.shapes, out.pixels_per_point);
    for (id, delta) in &out.textures_delta.set {
        renderer.update_texture(device, queue, *id, delta);
    }
    renderer.update_buffers(device, queue, encoder, &jobs, &desc);
    {
        let ops = match clear {
            Some(c) => wgpu::Operations {
                load: wgpu::LoadOp::Clear(c),
                store: wgpu::StoreOp::Store,
            },
            None => wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        };
        let mut rpass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            })
            .forget_lifetime();
        renderer.render(&mut rpass, &jobs, &desc);
    }
    for id in &out.textures_delta.free {
        renderer.free_texture(id);
    }
    repaint_delay
}

impl GpuWindowContext {
    /// `gpu_adapter`: the GPU chosen in Settings by name (`None` = automatic, see
    /// [`choose_adapter`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn init_with_options(
        event_loop: &ActiveEventLoop,
        title: &str,
        width: u32,
        height: u32,
        vsync: bool,
        gpu_adapter: Option<&str>,
    ) -> Self {
        println!("[inventia] Creating window ({width}x{height})...");
        let attrs = window_attributes(title)
            .with_visible(false)
            .with_inner_size(PhysicalSize::new(width, height))
            .with_min_inner_size(PhysicalSize::new(900, 600));
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));

        // One backend per instance, so no adapter is listed twice. On Windows every backend is
        // offered (Settings lets the user pick). Elsewhere GL is only a fallback when Vulkan finds
        // nothing: an unused EGL instance on the same window crashes when dropped (seen as
        // SIGSEGV on a Linux Wayland laptop with AMD + NVIDIA).
        let (candidate_backends, first_backend_only): (Vec<wgpu::Backends>, bool) =
            if let Some(b) = wgpu::Backends::from_env() {
                (vec![b], true)
            } else if cfg!(target_os = "windows") {
                (vec![wgpu::Backends::VULKAN, wgpu::Backends::DX12, wgpu::Backends::GL], false)
            } else {
                (vec![wgpu::Backends::VULKAN, wgpu::Backends::GL], true)
            };

        // Every adapter of every backend tried that can present to the window, in backend order.
        let mut sessions: Vec<(wgpu::Instance, wgpu::Surface<'static>)> = Vec::new();
        let mut adapters: Vec<(usize, wgpu::Adapter)> = Vec::new();
        for backends in candidate_backends {
            if first_backend_only && !adapters.is_empty() {
                break;
            }
            let inst = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                backends,
                flags: wgpu::InstanceFlags::default(),
                backend_options: wgpu::BackendOptions::default(),
            });
            let Ok(surf) = inst.create_surface(Arc::clone(&window)) else { continue };
            let found: Vec<wgpu::Adapter> =
                inst.enumerate_adapters(backends).into_iter().filter(|a| a.is_surface_supported(&surf)).collect();
            if found.is_empty() {
                continue;
            }
            let session = sessions.len();
            sessions.push((inst, surf));
            adapters.extend(found.into_iter().map(|a| (session, a)));
        }
        let candidates: Vec<AdapterCandidate> = adapters
            .iter()
            .map(|(_, a)| {
                let info = a.get_info();
                AdapterCandidate { name: info.name, device_type: info.device_type, backend: info.backend }
            })
            .collect();
        for c in &candidates {
            println!("[inventia] GPU available: {} ({:?}, {:?})", c.name, c.device_type, c.backend);
        }
        let adapter_names = adapter_names(&candidates);
        let (instance, surface, adapter, adapter_note) = match choose_adapter(&candidates, gpu_adapter) {
            Some(choice) => {
                let (session, adapter) = adapters.swap_remove(choice.index);
                let (instance, surface) = sessions.swap_remove(session);
                (instance, surface, adapter, choice.note)
            }
            None => {
                // No hardware adapter can present: the software rasterizer (WARP on Windows).
                let backends = if cfg!(target_os = "windows") { wgpu::Backends::DX12 } else { wgpu::Backends::all() };
                let inst = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                    backends,
                    flags: wgpu::InstanceFlags::default(),
                    backend_options: wgpu::BackendOptions::default(),
                });
                let surf = inst.create_surface(Arc::clone(&window)).expect("create window surface");
                let adapter = pollster::block_on(inst.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::None,
                    compatible_surface: Some(&surf),
                    force_fallback_adapter: true,
                }))
                .expect("find compatible GPU adapter");
                let note = format!("No GPU can draw to the window; using the software adapter {}", adapter.get_info().name);
                (inst, surf, adapter, Some(note))
            }
        };
        drop(adapters);
        drop(sessions);
        if let Some(note) = &adapter_note {
            log::warn!("{note}");
            println!("[inventia] {note}");
        }

        let ctx = pollster::block_on(Self::finish(window, instance, surface, adapter, adapter_names, adapter_note, vsync))
            .expect("request GPU device");
        ctx.window.set_visible(true);
        ctx.window.focus_window();
        ctx.window.request_redraw();
        println!("[inventia] GPU initialized: {} ({})", ctx.adapter_name, ctx.backend_name);
        ctx
    }

    /// Browser: starts the graphics (WebGPU, else WebGL2) on `canvas` and hands them to `ready`.
    #[cfg(target_arch = "wasm32")]
    pub fn start_on_canvas(event_loop: &ActiveEventLoop, canvas: web_sys::HtmlCanvasElement, vsync: bool, ready: impl FnOnce(Self) + 'static) {
        use winit::platform::web::WindowAttributesExtWebSys;
        let attrs = window_attributes("Inventia")
            .with_canvas(Some(canvas))
            // winit would swallow every key, also Ctrl+V and F5: `platform::keep_events` chooses.
            .with_prevent_default(false);
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => return log::error!("The canvas cannot be used: {e}"),
        };
        wasm_bindgen_futures::spawn_local(async move {
            let started = async {
                let instance = wgpu::util::new_instance_with_webgpu_detection(&wgpu::InstanceDescriptor {
                    backends: wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL,
                    flags: wgpu::InstanceFlags::default(),
                    backend_options: wgpu::BackendOptions::default(),
                })
                .await;
                let surface = instance.create_surface(Arc::clone(&window)).map_err(|e| e.to_string())?;
                let options = wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                };
                let adapter = instance.request_adapter(&options).await.ok_or("this browser offers neither WebGPU nor WebGL2")?;
                Self::finish(window, instance, surface, adapter, Vec::new(), None, vsync).await
            };
            match started.await {
                Ok(ctx) => {
                    ctx.window.focus_window();
                    crate::platform::hide_page_message();
                    ready(ctx);
                }
                Err(e) => {
                    log::error!("3D graphics could not start: {e}");
                    crate::platform::show_page_message(&format!("Inventia cannot draw here: {e}. Try a current Chrome, Edge or Firefox with hardware acceleration on."));
                }
            }
        });
    }

    async fn finish(
        window: Arc<Window>,
        instance: wgpu::Instance,
        surface: wgpu::Surface<'static>,
        adapter: wgpu::Adapter,
        adapter_names: Vec<String>,
        adapter_note: Option<String>,
        vsync: bool,
    ) -> Result<Self, String> {
        let info = adapter.get_info();
        let adapter_name = info.name.clone();
        let backend_name = format!("{:?}", info.backend);

        // WebGL2 has less than the default limits; its largest texture bounds the canvas.
        let required_limits = if info.backend == wgpu::Backend::Gl && cfg!(target_arch = "wasm32") {
            wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
        } else {
            wgpu::Limits::default()
        };
        let descriptor = wgpu::DeviceDescriptor { required_limits, ..Default::default() };
        let (device, queue) = adapter.request_device(&descriptor, None).await.map_err(|e| e.to_string())?;
        let surface_caps = surface.get_capabilities(&adapter);
        let size = window.inner_size();
        let surface_config = choose_surface_config_from_caps(&surface_caps, size.width, size.height, vsync);
        surface.configure(&device, &surface_config);

        let cad_renderer = CadViewportRenderer::new(
            &adapter,
            &device,
            surface_config.format,
            surface_config.width,
            surface_config.height,
        );
        let egui_ctx = egui::Context::default();
        crate::widgets::set_fonts(&egui_ctx);
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(&device, surface_config.format, None, 1, false);

        Ok(Self {
            window,
            instance,
            adapter,
            device,
            queue,
            surface,
            surface_config,
            surface_caps,
            last_egui_repaint_delay: std::time::Duration::from_secs(5),
            cad_renderer,
            egui_ctx,
            egui_state,
            egui_renderer,
            adapter_name,
            backend_name,
            adapter_names,
            adapter_note,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn init_with_size(
        event_loop: &ActiveEventLoop,
        title: &str,
        width: u32,
        height: u32,
        vsync: bool,
    ) -> Self {
        Self::init_with_options(
            event_loop,
            title,
            width,
            height,
            vsync,
            None,
        )
    }

    pub fn set_background_color(&mut self, rgb: [f32; 3]) {
        self.cad_renderer.set_background_color(rgb);
    }

    pub fn set_window_mode(&self, title: &str, _width: u32, _height: u32) {
        self.window.set_title(title);
        self.window.request_redraw();
    }

    pub fn set_vsync(&mut self, vsync: bool) {
        self.surface_config.present_mode = select_present_mode(&self.surface_caps, vsync);
        self.surface.configure(&self.device, &self.surface_config);
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.surface_config.width = width;
            self.surface_config.height = height;
            self.surface.configure(&self.device, &self.surface_config);
            self.cad_renderer.resize(&self.device, width, height);
        }
    }

    fn execute_frame<R>(
        &mut self,
        run_ui: impl FnMut(&egui::Context),
        draw_3d: impl FnOnce(&mut Self, &mut wgpu::CommandEncoder, &wgpu::TextureView) -> R,
    ) -> Option<R> {
        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.surface_config);
                return None;
            }
            Err(_) => return None,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame_enc"),
            });

        let drawn = draw_3d(self, &mut enc, &view);
        let repaint_delay = render_egui_pass(
            &self.egui_ctx,
            &mut self.egui_state,
            &mut self.egui_renderer,
            &self.window,
            &self.device,
            &self.queue,
            &mut enc,
            &view,
            self.surface_config.width,
            self.surface_config.height,
            None,
            run_ui,
        );
        self.last_egui_repaint_delay = repaint_delay;

        self.queue.submit(Some(enc.finish()));
        frame.present();
        Some(drawn)
    }

    pub fn render_frame_ex(
        &mut self,
        camera: &OrbitCamera,
        hovered_face_id: u32,
        selected_face_id: u32,
        hovered_edge_id: u32,
        section: inventia_render::SectionViewConfig,
        run_ui: impl FnMut(&egui::Context),
    ) -> Option<inventia_render::FramePath> {
        self.execute_frame(run_ui, |s, encoder, view| {
            s.cad_renderer.render_ex(
                &s.queue,
                encoder,
                view,
                camera,
                hovered_face_id,
                selected_face_id,
                hovered_edge_id,
                section,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_frame_split_ex(
        &mut self,
        left_camera: &OrbitCamera,
        right_camera: &OrbitCamera,
        hovered_face_id: u32,
        selected_face_id: u32,
        hovered_edge_id: u32,
        section: inventia_render::SectionViewConfig,
        run_ui: impl FnMut(&egui::Context),
    ) {
        let _ = self.execute_frame(run_ui, |s, encoder, view| {
            s.cad_renderer.render_split_ex(
                &s.queue,
                encoder,
                view,
                left_camera,
                right_camera,
                hovered_face_id,
                selected_face_id,
                hovered_edge_id,
                section,
            );
        });
    }
}

pub struct EguiSecondaryWindow {
    pub window: Arc<Window>,
    pub surface: wgpu::Surface<'static>,
    pub surface_config: wgpu::SurfaceConfiguration,
    pub egui_ctx: egui::Context,
    pub egui_state: egui_winit::State,
    pub egui_renderer: egui_wgpu::Renderer,
}

impl EguiSecondaryWindow {
    pub fn new(
        event_loop: &ActiveEventLoop,
        gpu: &GpuWindowContext,
        title: &str,
        width: u32,
        height: u32,
    ) -> Self {
        let attrs = window_attributes(title)
            .with_visible(true)
            .with_inner_size(PhysicalSize::new(width, height));
        let window = Arc::new(event_loop.create_window(attrs).expect("create secondary window"));
        let surface = gpu
            .instance
            .create_surface(Arc::clone(&window))
            .expect("create secondary surface");
        let surface_config = choose_surface_config(&surface, &gpu.adapter, width, height, true);
        surface.configure(&gpu.device, &surface_config);

        let egui_ctx = egui::Context::default();
        crate::widgets::set_fonts(&egui_ctx);
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer =
            egui_wgpu::Renderer::new(&gpu.device, surface_config.format, None, 1, false);

        Self {
            window,
            surface,
            surface_config,
            egui_ctx,
            egui_state,
            egui_renderer,
        }
    }

    pub fn window_id(&self) -> winit::window::WindowId {
        self.window.id()
    }
    pub fn request_redraw(&self) {
        self.window.request_redraw();
    }

    pub fn on_window_event(
        &mut self,
        gpu: &GpuWindowContext,
        event: &winit::event::WindowEvent,
    ) -> bool {
        if let winit::event::WindowEvent::Resized(size) = event
            && size.width > 0
            && size.height > 0
        {
            self.surface_config.width = size.width;
            self.surface_config.height = size.height;
            self.surface.configure(&gpu.device, &self.surface_config);
        }
        let _ = self.egui_state.on_window_event(&self.window, event);
        matches!(event, winit::event::WindowEvent::CloseRequested)
    }

    pub fn render(&mut self, gpu: &GpuWindowContext, run_ui: impl FnMut(&egui::Context)) {
        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&gpu.device, &self.surface_config);
                return;
            }
            Err(_) => return,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sec_enc"),
            });
        let dark_clear = Some(wgpu::Color {
            r: 0.11,
            g: 0.12,
            b: 0.15,
            a: 1.0,
        });

        render_egui_pass(
            &self.egui_ctx,
            &mut self.egui_state,
            &mut self.egui_renderer,
            &self.window,
            &gpu.device,
            &gpu.queue,
            &mut enc,
            &view,
            self.surface_config.width,
            self.surface_config.height,
            dark_clear,
            run_ui,
        );

        gpu.queue.submit(Some(enc.finish()));
        frame.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, device_type: wgpu::DeviceType, backend: wgpu::Backend) -> AdapterCandidate {
        AdapterCandidate { name: name.into(), device_type, backend }
    }

    fn laptop() -> Vec<AdapterCandidate> {
        use wgpu::{Backend::*, DeviceType::*};
        vec![
            gpu("Intel(R) Arc(TM) Graphics", IntegratedGpu, Vulkan),
            gpu("NVIDIA GeForce RTX 5080 Laptop GPU", DiscreteGpu, Vulkan),
            gpu("Intel(R) Arc(TM) Graphics", IntegratedGpu, Dx12),
            gpu("NVIDIA GeForce RTX 5080 Laptop GPU", DiscreteGpu, Dx12),
            gpu("Microsoft Basic Render Driver", Cpu, Dx12),
        ]
    }

    #[test]
    fn every_client_window_starts_with_the_logo_icon() {
        // Both the main window (`init_with_options`) and secondary windows
        // (`EguiSecondaryWindow::new`) build on `window_attributes`.
        let attrs = window_attributes("Inventia");
        assert!(attrs.window_icon.is_some(), "window / taskbar icon set");
        assert_eq!(attrs.title, "Inventia");
    }

    #[test]
    fn the_gpu_named_in_settings_is_used_exactly() {
        let c = laptop();
        let pick = choose_adapter(&c, Some("Intel(R) Arc(TM) Graphics")).unwrap();
        assert_eq!(pick, AdapterChoice { index: 0, note: None }, "the iGPU even though a dGPU exists");
        let pick = choose_adapter(&c, Some("NVIDIA GeForce RTX 5080 Laptop GPU")).unwrap();
        assert_eq!(pick, AdapterChoice { index: 1, note: None });
    }

    #[test]
    fn automatic_prefers_the_discrete_gpu_and_never_the_software_one() {
        let c = laptop();
        assert_eq!(choose_adapter(&c, None), Some(AdapterChoice { index: 1, note: None }));
        let soft_first = vec![gpu("Microsoft Basic Render Driver", wgpu::DeviceType::Cpu, wgpu::Backend::Dx12), c[0].clone()];
        assert_eq!(choose_adapter(&soft_first, None).unwrap().index, 1);
    }

    #[test]
    fn a_missing_named_gpu_falls_back_with_a_note_saying_so() {
        let pick = choose_adapter(&laptop(), Some("AMD Radeon RX 7900")).unwrap();
        assert_eq!(pick.index, 1, "automatic choice");
        let note = pick.note.expect("the fallback is reported, not silent");
        assert!(note.contains("AMD Radeon RX 7900") && note.contains("RTX 5080"), "{note}");
        assert_eq!(choose_adapter(&[], Some("x")), None);
    }

    #[test]
    fn settings_list_each_gpu_once_by_name() {
        assert_eq!(
            adapter_names(&laptop()),
            vec!["Intel(R) Arc(TM) Graphics", "NVIDIA GeForce RTX 5080 Laptop GPU", "Microsoft Basic Render Driver"]
        );
    }
}
