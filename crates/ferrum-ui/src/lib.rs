pub mod keymap;

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use ferrum_vmm::virtio::gpu::SharedFrame;
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::Key;
use winit::window::{Window, WindowId};

use crate::keymap::{KeyMapper, TouchEvent};

pub struct EmulatorConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub whpx_ready: bool,
    pub frame_in: Option<Arc<Mutex<Option<SharedFrame>>>>,
    pub touch_out: Option<Arc<Mutex<VecDeque<TouchEvent>>>>,
}

impl Default for EmulatorConfig {
    fn default() -> Self {
        Self {
            title: String::from("FerrumDroid — Rust Android Emulator"),
            width: 1280,
            height: 720,
            whpx_ready: false,
            frame_in: None,
            touch_out: None,
        }
    }
}

struct App {
    config: EmulatorConfig,
    window: Option<Rc<Window>>,
    surface: Option<Surface<Rc<Window>, Rc<Window>>>,
    mapper: KeyMapper,
    last_touch: Option<(f32, f32)>,
    mouse_down: bool,
    last_frame: Option<SharedFrame>,
}

impl App {
    fn new(config: EmulatorConfig) -> Self {
        Self {
            config,
            window: None,
            surface: None,
            mapper: KeyMapper::default(),
            last_touch: None,
            mouse_down: false,
            last_frame: None,
        }
    }

    fn push_touch(&mut self, ev: TouchEvent) {
        match ev {
            TouchEvent::Down { x, y, .. } | TouchEvent::Move { x, y, .. } => {
                self.last_touch = Some((x, y));
            }
            TouchEvent::Up { .. } => {
                self.last_touch = None;
            }
        }
        if let Some(q) = &self.config.touch_out {
            if let Ok(mut guard) = q.lock() {
                guard.push_back(ev);
            }
        }
    }

    fn render(&mut self) {
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let _ = surface.resize(
            NonZeroU32::new(size.width).unwrap(),
            NonZeroU32::new(size.height).unwrap(),
        );
        let Ok(mut buffer) = surface.buffer_mut() else {
            return;
        };

        let w = size.width as usize;
        let h = size.height as usize;

        // If a new guest VirtIO-GPU frame arrived, take ownership and cache it
        if let Some(new_frame) = self
            .config
            .frame_in
            .as_ref()
            .and_then(|f| f.lock().ok().and_then(|mut g| g.take()))
        {
            self.last_frame = Some(new_frame);
        }

        if let Some(frame) = &self.last_frame {
            let fw = frame.width as usize;
            let fh = frame.height as usize;
            if fw == w && fh == h && frame.pixels.len() >= w * h {
                buffer[..w * h].copy_from_slice(&frame.pixels[..w * h]);
            } else if fw > 0 && fh > 0 && frame.pixels.len() >= fw * fh {
                for y in 0..h {
                    let sy = (y * fh) / h;
                    let dst_row = y * w;
                    let src_row = sy * fw;
                    for x in 0..w {
                        let sx = (x * fw) / w;
                        buffer[dst_row + x] = frame.pixels[src_row + sx];
                    }
                }
            }
        } else {
            // Launcher / Standby background (0x00RRGGBB)
            for y in 0..h {
                let shade = 18 + ((y * 16) / h.max(1)) as u32;
                let color = (shade << 16) | ((shade + 4) << 8) | (shade + 12);
                let row_start = y * w;
                for x in 0..w {
                    buffer[row_start + x] = color;
                }
            }

            let pad_x = w / 16;
            let pad_y = h / 14;
            draw_rect(
                &mut buffer,
                w,
                h,
                pad_x,
                pad_y,
                w.saturating_sub(pad_x * 2),
                h.saturating_sub(pad_y * 2),
                0x0010_141C,
            );

            let status_color = if self.config.whpx_ready {
                0x0022_C55E
            } else {
                0x00F5_9E0B
            };
            draw_rect(
                &mut buffer,
                w,
                h,
                pad_x,
                pad_y,
                w.saturating_sub(pad_x * 2),
                4,
                status_color,
            );

            let dpad = self.mapper.dpad_center();
            let dx = (dpad.x * w as f32) as usize;
            let dy = (dpad.y * h as f32) as usize;
            draw_rect(
                &mut buffer,
                w,
                h,
                dx.saturating_sub(32),
                dy.saturating_sub(32),
                64,
                64,
                0x002A_3444,
            );
        }

        // Draw active touch indicator overlay
        if let Some((tx, ty)) = self.last_touch {
            let px = (tx * w as f32) as usize;
            let py = (ty * h as f32) as usize;
            draw_rect(
                &mut buffer,
                w,
                h,
                px.saturating_sub(10),
                py.saturating_sub(10),
                20,
                20,
                0x00E1_4D2A,
            );
        }

        let _ = buffer.present();
    }
}

fn draw_rect(
    buf: &mut [u32],
    bw: usize,
    bh: usize,
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    color: u32,
) {
    let x_end = (x + rw).min(bw);
    let y_end = (y + rh).min(bh);
    for py in y..y_end {
        let row = py * bw;
        for px in x..x_end {
            buf[row + px] = color;
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let attrs = Window::default_attributes()
                .with_title(&self.config.title)
                .with_inner_size(LogicalSize::new(self.config.width, self.config.height));
            let window = Rc::new(event_loop.create_window(attrs).expect("create_window failed"));
            let context = Context::new(window.clone()).expect("softbuffer Context failed");
            let surface = Surface::new(&context, window.clone()).expect("softbuffer Surface failed");
            self.window = Some(window);
            self.surface = Some(surface);
            self.render();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key: Key::Character(s),
                        state,
                        ..
                    },
                ..
            } => {
                if let Some(ch) = s.chars().next() {
                    let pressed = state == ElementState::Pressed;
                    if let Some(ev) = self.mapper.on_key(ch, pressed) {
                        self.push_touch(ev);
                        if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.mouse_down {
                    if let Some(size) = self.window.as_ref().map(|w| w.inner_size()) {
                        if size.width > 0 && size.height > 0 {
                            let nx = (position.x as f32 / size.width as f32).clamp(0.0, 1.0);
                            let ny = (position.y as f32 / size.height as f32).clamp(0.0, 1.0);
                            self.push_touch(TouchEvent::Move { id: 2, x: nx, y: ny });
                            if let Some(w) = &self.window {
                                w.request_redraw();
                            }
                        }
                    }
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                self.mouse_down = state == ElementState::Pressed;
                if !self.mouse_down {
                    self.push_touch(TouchEvent::Up { id: 2 });
                } else if let Some((x, y)) = self.last_touch {
                    self.push_touch(TouchEvent::Down { id: 2, x, y });
                }
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.config.frame_in.is_some() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(8),
            ));
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }
}

pub fn run_emulator_window(config: EmulatorConfig) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let mut app = App::new(config);
    event_loop.run_app(&mut app)?;
    Ok(())
}
