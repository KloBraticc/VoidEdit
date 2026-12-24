use std::error::Error;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportBuilder, ViewportId};
use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
use voidedit_ui::App;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle};
use winit::window::{Window, WindowId};

type Failure = Box<dyn Error>;

const HIDDEN_INTERVAL: Duration = Duration::from_millis(100);
const DEFAULT_REFRESH: u32 = 60_000;

struct Pace {
    interval: Duration,
    slot: Instant,
    wake: Option<Instant>,
}

impl Pace {
    fn new(interval: Duration, now: Instant) -> Self {
        Self { interval, slot: now, wake: None }
    }

    fn ask(&mut self, when: Instant) {
        self.wake = Some(self.wake.map_or(when, |wake| wake.min(when)));
    }

    fn begin(&mut self, now: Instant) {
        self.wake = None;
        self.slot = (self.slot + self.interval).max(now.checked_sub(self.interval).unwrap_or(now)).min(now);
    }

    fn due(&self, hidden: bool) -> Option<Instant> {
        let interval = if hidden { HIDDEN_INTERVAL } else { self.interval };
        self.wake.map(|wake| wake.max(self.slot + interval))
    }
}

struct Screen {
    surface: softbuffer::Surface<OwnedDisplayHandle, Arc<Window>>,
    input: egui_winit::State,
    window: Arc<Window>,
    painter: EguiSoftwareRender,
    app: App,
    size: (usize, usize),
    covered: bool,
    pace: Pace,
}

impl Screen {
    fn hidden(&self) -> bool {
        let size = self.window.inner_size();
        self.covered || size.width == 0 || size.height == 0
    }

    fn frame(&mut self) -> Result<bool, Failure> {
        self.pace.begin(Instant::now());
        let context = self.input.egui_ctx().clone();
        let info = self.input.egui_input_mut().viewports.entry(ViewportId::ROOT).or_default();
        egui_winit::update_viewport_info(info, &context, &self.window, false);
        let events = self.input.take_egui_input(&self.window);
        let output = context.run_ui(events, |ui| self.app.show(ui));
        self.input.handle_platform_output(&self.window, output.platform_output);
        let size = self.window.inner_size();
        match (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            (Some(width), Some(height)) if !self.covered => {
                self.size = (size.width as usize, size.height as usize);
                let shapes = context.tessellate(output.shapes, output.pixels_per_point);
                self.surface.resize(width, height)?;
                let mut buffer = self.surface.buffer_mut()?;
                buffer.fill(0);
                let mut target = BufferMutRef::new(bytemuck::cast_slice_mut(&mut buffer), self.size.0, self.size.1);
                self.painter.render(&mut target, &shapes, &output.textures_delta, output.pixels_per_point);
                buffer.present()?;
            }
            _ => self.painter.render_to_canvas(self.size.0, self.size.1, &[], &output.textures_delta, output.pixels_per_point),
        }
        let info = self.input.egui_input_mut().viewports.entry(ViewportId::ROOT).or_default();
        for viewport in output.viewport_output.into_values() {
            egui_winit::process_viewport_commands(&context, info, viewport.commands, &self.window, &mut Vec::new());
        }
        Ok(info.close_requested())
    }
}

struct Software<F> {
    screen: Option<Screen>,
    display: softbuffer::Context<OwnedDisplayHandle>,
    context: egui::Context,
    viewport: ViewportBuilder,
    create: Option<F>,
    failure: Option<Failure>,
}

impl<F: FnOnce(&egui::Context) -> App> Software<F> {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Failure> {
        let Some(create) = self.create.take() else { return Ok(()) };
        let window = Arc::new(egui_winit::create_window(&self.context, event_loop, &self.viewport)?);
        let surface = softbuffer::Surface::new(&self.display, window.clone())?;
        let input = egui_winit::State::new(self.context.clone(), ViewportId::ROOT, &window, Some(window.scale_factor() as f32), None, None);
        let painter = EguiSoftwareRender::new(ColorFieldOrder::Bgra).with_allow_raster_opt(false);
        let pace = Pace::new(refresh_interval(&window), Instant::now());
        let mut screen = Screen { surface, input, window, painter, app: create(&self.context), size: (1, 1), covered: false, pace };
        screen.frame()?;
        screen.window.set_visible(true);
        screen.window.request_redraw();
        self.screen = Some(screen);
        Ok(())
    }

    fn settle(&mut self, event_loop: &ActiveEventLoop, outcome: Result<bool, Failure>) {
        match outcome {
            Ok(false) => {}
            Ok(true) => event_loop.exit(),
            Err(failure) => {
                self.failure = Some(failure);
                event_loop.exit();
            }
        }
    }
}

impl<F: FnOnce(&egui::Context) -> App> ApplicationHandler<Instant> for Software<F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let outcome = self.open(event_loop).map(|_| false);
        self.settle(event_loop, outcome);
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, when: Instant) {
        if let Some(screen) = &mut self.screen {
            screen.pace.ask(when);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _window: WindowId, event: WindowEvent) {
        let Some(screen) = &mut self.screen else { return };
        match &event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => return event_loop.exit(),
            WindowEvent::RedrawRequested => {
                let outcome = screen.frame();
                return self.settle(event_loop, outcome);
            }
            WindowEvent::KeyboardInput { is_synthetic: true, event, .. } if event.state == ElementState::Pressed => return,
            WindowEvent::Occluded(covered) => screen.covered = *covered,
            WindowEvent::Moved(_) => screen.pace.interval = refresh_interval(&screen.window),
            _ => {}
        }
        if !screen.input.on_window_event(&screen.window, &event).repaint {
            return;
        }
        if matches!(event, WindowEvent::Resized(_)) {
            screen.window.request_redraw();
        } else {
            screen.pace.ask(Instant::now());
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(screen) = &mut self.screen else { return };
        event_loop.set_control_flow(match screen.pace.due(screen.hidden()) {
            Some(due) if due > Instant::now() => ControlFlow::WaitUntil(due),
            Some(_) => {
                screen.pace.wake = None;
                screen.window.request_redraw();
                ControlFlow::Wait
            }
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(screen) = &mut self.screen {
            screen.window.set_visible(false);
            screen.app.close();
        }
    }
}

fn refresh_interval(window: &Window) -> Duration {
    let refresh = window.current_monitor().and_then(|monitor| monitor.refresh_rate_millihertz()).unwrap_or(DEFAULT_REFRESH);
    Duration::from_secs_f64(1000.0 / refresh.max(1000) as f64)
}

pub fn run(viewport: ViewportBuilder, create: impl FnOnce(&egui::Context) -> App) -> Result<(), Failure> {
    let event_loop = EventLoop::<Instant>::with_user_event().build()?;
    let display = softbuffer::Context::new(event_loop.owned_display_handle())?;
    let context = egui::Context::default();
    let proxy = event_loop.create_proxy();
    context.set_request_repaint_callback(move |info| {
        if let Some(when) = Instant::now().checked_add(info.delay) {
            let _ = proxy.send_event(when);
        }
    });
    let mut software = Software { screen: None, display, context, viewport: viewport.with_visible(false), create: Some(create), failure: None };
    event_loop.run_app(&mut software)?;
    software.failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(10);

    #[test]
    fn a_later_request_waits_for_its_time() {
        let start = Instant::now();
        let mut pace = Pace::new(FRAME, start);
        assert_eq!(pace.due(false), None);
        pace.ask(start + Duration::from_secs(2));
        assert_eq!(pace.due(false), Some(start + Duration::from_secs(2)));
        pace.ask(start + Duration::from_secs(1));
        pace.ask(start + Duration::from_secs(3));
        assert_eq!(pace.due(false), Some(start + Duration::from_secs(1)));
        pace.begin(start + Duration::from_secs(1));
        assert_eq!(pace.due(false), None);
    }

    #[test]
    fn constant_requests_keep_the_screen_rhythm() {
        let start = Instant::now();
        let mut pace = Pace::new(FRAME, start);
        let mut now = start;
        for _ in 0..100 {
            pace.ask(now);
            now = pace.due(false).unwrap() + Duration::from_millis(1);
            pace.begin(now);
        }
        assert_eq!(now, start + FRAME * 100 + Duration::from_millis(1));
        pace.ask(now);
        assert!(pace.due(true).unwrap() >= now + HIDDEN_INTERVAL - FRAME);
    }
}
