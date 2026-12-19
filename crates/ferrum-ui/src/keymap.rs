use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPoint {
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchEvent {
    Down { id: u8, x: f32, y: f32 },
    Move { id: u8, x: f32, y: f32 },
    Up { id: u8 },
}

/// Maps PC keyboard keys (WASD virtual d-pad + action keys) to normalized [0.0..1.0] touch coordinates.
pub struct KeyMapper {
    dpad_center: TouchPoint,
    dpad_radius: f32,
    wasd_pressed: HashSet<char>,
    bindings: HashMap<char, TouchPoint>,
}

impl Default for KeyMapper {
    fn default() -> Self {
        let mut bindings = HashMap::new();
        // Default MOBA / Action RPG layout (normalized screen coordinates)
        bindings.insert(' ', TouchPoint { x: 0.85, y: 0.80 }); // Jump / Attack
        bindings.insert('j', TouchPoint { x: 0.78, y: 0.72 }); // Skill 1
        bindings.insert('k', TouchPoint { x: 0.83, y: 0.62 }); // Skill 2
        bindings.insert('l', TouchPoint { x: 0.90, y: 0.56 }); // Ultimate
        Self {
            dpad_center: TouchPoint { x: 0.18, y: 0.76 },
            dpad_radius: 0.08,
            wasd_pressed: HashSet::new(),
            bindings,
        }
    }
}

impl KeyMapper {
    pub fn on_key(&mut self, key: char, pressed: bool) -> Option<TouchEvent> {
        let lower = key.to_ascii_lowercase();
        if matches!(lower, 'w' | 'a' | 's' | 'd') {
            let was_active = !self.wasd_pressed.is_empty();
            if pressed {
                self.wasd_pressed.insert(lower);
            } else {
                self.wasd_pressed.remove(&lower);
            }
            if self.wasd_pressed.is_empty() {
                return if was_active {
                    Some(TouchEvent::Up { id: 0 })
                } else {
                    None
                };
            }
            let (mut dx, mut dy) = (0.0f32, 0.0f32);
            if self.wasd_pressed.contains(&'w') {
                dy -= 1.0;
            }
            if self.wasd_pressed.contains(&'s') {
                dy += 1.0;
            }
            if self.wasd_pressed.contains(&'a') {
                dx -= 1.0;
            }
            if self.wasd_pressed.contains(&'d') {
                dx += 1.0;
            }
            let len = (dx * dx + dy * dy).sqrt().max(1.0);
            let x = self.dpad_center.x + (dx / len) * self.dpad_radius;
            let y = self.dpad_center.y + (dy / len) * self.dpad_radius;
            return Some(if was_active {
                TouchEvent::Move { id: 0, x, y }
            } else {
                TouchEvent::Down { id: 0, x, y }
            });
        }

        self.bindings.get(&lower).map(|pt| {
            if pressed {
                TouchEvent::Down {
                    id: 1,
                    x: pt.x,
                    y: pt.y,
                }
            } else {
                TouchEvent::Up { id: 1 }
            }
        })
    }

    pub fn dpad_center(&self) -> TouchPoint {
        self.dpad_center
    }

    pub fn bindings(&self) -> &HashMap<char, TouchPoint> {
        &self.bindings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasd_maps_to_virtual_dpad_touch() {
        let mut mapper = KeyMapper::default();
        let ev = mapper.on_key('w', true).unwrap();
        match ev {
            TouchEvent::Down { id: 0, x, y } => {
                assert!((x - 0.18).abs() < 1e-4);
                assert!(y < 0.76);
            }
            _ => panic!("Expected Down event"),
        }
        assert_eq!(mapper.on_key('w', false), Some(TouchEvent::Up { id: 0 }));
    }

    #[test]
    fn action_key_maps_to_skill_button() {
        let mut mapper = KeyMapper::default();
        let ev = mapper.on_key('j', true).unwrap();
        assert!(matches!(ev, TouchEvent::Down { id: 1, .. }));
    }
}
