pub mod keymap;

use std::num::NonZeroU32;
use std::rc::Rc;

use anyhow::Result;
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::Key;
use winit::window::{Window, WindowId};

use crate::keymap::{KeyMapper, TouchEvent};

pub struct EmulatorConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub whpx_ready: bool,
}

impl Default for EmulatorConfig {
    fn default() -> Self {
        Self {
            title: String::from("FerrumDroid — Rust Android Emulator"),
            width: 1280,
            height: 720,
            whpx_ready: false,
        }
    }
}

struct App {
    config: EmulatorConfig,
    window: Option<Rc<Window>>,
    surface: Option<Surface<Rc<Window>, Rc<Window>>>,
    mapper: KeyMapper,
    last_touch: Option<(f32, f32)>,
}

impl App {
    fn new(config: EmulatorConfig) -> Self {
        Self {
            config,
            window: None,
            surface: None,
            mapper: KeyMapper::default(),
            last_touch: None,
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

        // Clean dark gradient background (0x00RRGGBB)
        for y in 0..h {
            let shade = 18 + ((y * 16) / h.max(1)) as u32;
            let color = (shade << 16) | ((shade + 4) << 8) | (shade + 12);
            let row_start = y * w;
            for x in 0..w {
                buffer[row_start + x] = color;
            }
        }

        // Draw Android viewport frame (16:9 centered area)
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

        // Top status bar indicator (green if WHPX active, amber otherwise)
        let status_color = if self.config.whpx_ready {
            0x0022_C55E
        } else {
            0x00F5_9E0B
        };
        draw_rect(&mut buffer, w, h, pad_x, pad_y, w.saturating_sub(pad_x * 2), 4, status_color);

        // Draw KeyMapper D-Pad overlay circle/box
        let dpad = self.mapper.dpad_center();
        let dx = (dpad.x * w as f32) as usize;
        let dy = (dpad.y * h as f32) as usize;
        draw_rect(&mut buffer, w, h, dx.saturating_sub(32), dy.saturating_sub(32), 64, 64, 0x002A_3444);

        // Draw active touch indicator
        if let Some((tx, ty)) = self.last_touch {
            let px = (tx * w as f32) as usize;
            let py = (ty * h as f32) as usize;
            draw_rect(&mut buffer, w, h, px.saturating_sub(10), py.saturating_sub(10), 20, 20, 0x00E1_4D2A);
        }

        let _ = buffer.present();
    }
}

fn draw_rect(buf: &mut [u32], bw: usize, bh: usize, x: usize, y: usize, rw: usize, rh: usize, color: u32) {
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
                        match ev {
                            TouchEvent::Down { x, y, .. } | TouchEvent::Move { x, y, .. } => {
                                self.last_touch = Some((x, y));
                            }
                            TouchEvent::Up { .. } => {
                                self.last_touch = None;
                            }
                        }
                        if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                self.last_touch = None;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            _ => {}
        }
    }
}

pub fn run_emulator_window(config: EmulatorConfig) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let mut app = App::new(config);
    event_loop.run_app(&mut app)?;
    Ok(())
}
