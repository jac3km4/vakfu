use bevy::ecs::system::SystemParam;
use bevy::input::ButtonState;
use bevy::input::mouse::{MouseButtonInput, MouseScrollUnit, MouseWheel};
use bevy::prelude::*;
use bevy_egui::{EguiContext, PrimaryEguiContext, egui};

/// Render layer containing every map sprite.
pub const WORLD_LAYER: usize = 0;
/// Render layer containing editor ghosts, grids and selection outlines.
///
/// A dedicated camera draws this layer after the world camera, so overlay
/// depth never has to be interleaved with map sprite Z.
pub const OVERLAY_LAYER: usize = 1;

/// Marks the camera that follows [`CameraController`] and draws the map.
#[derive(Component)]
pub struct MainCamera;

/// Marks the camera that draws the editor overlay layer on top of the map.
#[derive(Component)]
pub struct OverlayCamera;

#[derive(Clone, Resource)]
pub struct CameraController {
    /// The mouse button currently driving a pan drag, if any.
    pub drag_button: Option<MouseButton>,
    pub last_cursor_position: Option<Vec2>,

    pub target_position: Vec3,
    pub current_position: Vec3,

    pub target_zoom: f32,
    pub current_zoom: f32,

    pub position_smoothness: f32,
    pub zoom_smoothness: f32,

    pub drag_sensitivity: f32,
    pub zoom_sensitivity: f32,

    pub editor_mode: bool,
    pub canvas_rect: Option<Rect>,
}

impl Default for CameraController {
    fn default() -> Self {
        Self {
            drag_button: None,
            last_cursor_position: None,
            target_position: Vec3::ZERO,
            current_position: Vec3::ZERO,
            target_zoom: 1.0,
            current_zoom: 1.0,
            position_smoothness: 0.25,
            zoom_smoothness: 0.25,
            drag_sensitivity: 1.,
            zoom_sensitivity: 0.25,
            editor_mode: false,
            canvas_rect: None,
        }
    }
}

impl CameraController {
    /// Handles a mouse button event for camera panning.
    pub fn on_mouse_button(
        &mut self,
        button: MouseButton,
        state: ButtonState,
        space_held: bool,
        over_ui: bool,
        cursor_pos: Option<Vec2>,
    ) {
        let is_pan_button = if self.editor_mode {
            button == MouseButton::Middle
                || button == MouseButton::Right
                || (button == MouseButton::Left && space_held)
        } else {
            button == MouseButton::Left
        };
        match state {
            ButtonState::Pressed if self.drag_button.is_none() && is_pan_button && !over_ui => {
                self.drag_button = Some(button);
                // Seed from the press position so the first move yields a delta.
                self.last_cursor_position = cursor_pos;
            }
            ButtonState::Released if self.drag_button == Some(button) => {
                self.drag_button = None;
                self.last_cursor_position = None;
            }
            _ => {}
        }
    }

    /// Applies a pointer move to the active pan drag.
    pub fn on_cursor_moved(&mut self, position: Vec2) {
        if self.drag_button.is_some() {
            if let Some(last_position) = self.last_cursor_position {
                let delta = position - last_position;
                // Invert X for natural map movement.
                self.target_position += Vec3::new(
                    -delta.x * self.drag_sensitivity * self.current_zoom,
                    delta.y * self.drag_sensitivity * self.current_zoom,
                    0.0,
                );
            }
            self.last_cursor_position = Some(position);
        } else {
            self.last_cursor_position = None;
        }
    }

    /// Pans the camera with keyboard input in editor mode.
    pub fn on_keyboard_pan(&mut self, pan: Vec2, dt: f32) {
        if !self.editor_mode || pan == Vec2::ZERO {
            return;
        }
        let speed = 600.0 * self.current_zoom * dt;
        self.target_position += (pan.normalize() * speed).extend(0.0);
    }

    /// Applies a wheel event to the target zoom.
    pub fn on_scroll(&mut self, delta: f32, unit: MouseScrollUnit) {
        let scroll_amount = match unit {
            MouseScrollUnit::Line => delta,
            MouseScrollUnit::Pixel => delta / 16.0,
        };
        let zoom_delta = scroll_amount * self.zoom_sensitivity;
        self.target_zoom -= zoom_delta;
        let min_zoom = if self.editor_mode { 0.25 } else { 1.0 };
        self.target_zoom = self.target_zoom.clamp(min_zoom, 20.0);
    }
}

pub fn is_pointer_over_ui(
    ctx: &mut egui::Context,
    canvas_rect: Option<Rect>,
    cursor_pos: Option<Vec2>,
) -> bool {
    if ctx.is_pointer_over_egui() || ctx.egui_is_using_pointer() || ctx.any_popup_open() {
        return true;
    }
    if let Some(rect) = canvas_rect {
        let pos = cursor_pos.or_else(|| {
            ctx.input(|i| i.pointer.latest_pos())
                .map(|p| Vec2::new(p.x, p.y))
        });
        if let Some(pos) = pos {
            return !rect.contains(pos);
        }
    }
    false
}

/// Pointer and keyboard capture state of the primary egui context.
pub struct EguiInputState {
    /// Cursor position in window coordinates, if the pointer is in the window.
    pub cursor_pos: Option<Vec2>,
    /// Whether egui owns the pointer (or the cursor is outside the map canvas).
    pub over_ui: bool,
    /// Whether an egui widget currently wants keyboard input.
    pub wants_keyboard: bool,
}

/// Reads the cursor and egui capture state shared by the camera and editor
/// systems, so they all agree on when the pointer or keyboard belongs to the UI.
pub fn egui_input_state(
    windows: &Query<'_, '_, &'static Window>,
    egui_contexts: &mut Query<'_, '_, &'static mut EguiContext, With<PrimaryEguiContext>>,
    canvas_rect: Option<Rect>,
) -> EguiInputState {
    let cursor_pos = windows.single().ok().and_then(Window::cursor_position);
    let mut state = EguiInputState {
        cursor_pos,
        over_ui: false,
        wants_keyboard: false,
    };
    for mut context in egui_contexts.iter_mut() {
        let ctx = context.get_mut();
        state.over_ui |= is_pointer_over_ui(ctx, canvas_rect, cursor_pos);
        state.wants_keyboard |= ctx.egui_wants_keyboard_input();
    }
    state
}

#[derive(SystemParam)]
pub struct CameraInput<'w, 's> {
    time: Res<'w, Time>,
    keys: Res<'w, ButtonInput<KeyCode>>,
    windows: Query<'w, 's, &'static Window>,
    mouse_button_input_events: MessageReader<'w, 's, MouseButtonInput>,
    cursor_moved_events: MessageReader<'w, 's, CursorMoved>,
    mouse_wheel_events: MessageReader<'w, 's, MouseWheel>,
    egui_contexts: Query<'w, 's, &'static mut EguiContext, With<PrimaryEguiContext>>,
}

pub fn camera_controller_system(
    input: CameraInput<'_, '_>,
    mut state: ResMut<'_, CameraController>,
) {
    let CameraInput {
        time,
        keys,
        windows,
        mut mouse_button_input_events,
        mut cursor_moved_events,
        mut mouse_wheel_events,
        mut egui_contexts,
    } = input;
    let EguiInputState {
        cursor_pos,
        over_ui: is_over_egui,
        wants_keyboard,
    } = egui_input_state(&windows, &mut egui_contexts, state.canvas_rect);

    let space_held = keys.pressed(KeyCode::Space);
    for event in mouse_button_input_events.read() {
        state.on_mouse_button(
            event.button,
            event.state,
            space_held,
            is_over_egui,
            cursor_pos,
        );
    }

    for event in cursor_moved_events.read() {
        state.on_cursor_moved(event.position);
    }

    if !wants_keyboard {
        let mut pan = Vec2::ZERO;
        if keys.pressed(KeyCode::KeyW) || keys.pressed(KeyCode::ArrowUp) {
            pan.y += 1.0;
        }
        if keys.pressed(KeyCode::KeyS) || keys.pressed(KeyCode::ArrowDown) {
            pan.y -= 1.0;
        }
        if keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft) {
            pan.x -= 1.0;
        }
        if keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight) {
            pan.x += 1.0;
        }
        state.on_keyboard_pan(pan, time.delta_secs());
    }

    for event in mouse_wheel_events.read() {
        if !is_over_egui {
            state.on_scroll(event.y, event.unit);
        }
    }
}

pub fn camera_system(
    time: Res<'_, Time>,
    mut cameras: Query<'_, '_, &mut Transform, With<MainCamera>>,
    mut controller: ResMut<'_, CameraController>,
) -> Result {
    if controller.current_position == controller.target_position
        && controller.current_zoom == controller.target_zoom
    {
        return Ok(());
    }

    let Ok(mut transform) = cameras.single_mut() else {
        return Ok(());
    };

    let dt = time.delta_secs();
    let pos_factor = 1.0 - (1.0 - controller.position_smoothness.clamp(0.0, 0.999)).powf(dt * 60.0);
    let zoom_factor = 1.0 - (1.0 - controller.zoom_smoothness.clamp(0.0, 0.999)).powf(dt * 60.0);

    controller.current_position = smooth_position(
        controller.current_position,
        controller.target_position,
        pos_factor,
    );

    controller.current_zoom =
        smooth_zoom(controller.current_zoom, controller.target_zoom, zoom_factor);

    let mut next_transform = *transform;
    next_transform.translation.x = controller.current_position.x;
    next_transform.translation.y = controller.current_position.y;
    next_transform.scale = Vec3::splat(controller.current_zoom);
    transform.set_if_neq(next_transform);

    Ok(())
}

fn smooth_position(current: Vec3, target: Vec3, factor: f32) -> Vec3 {
    let next = current.lerp(target, factor.clamp(0.0, 1.0));
    if next.distance_squared(target) <= 0.01 * 0.01 {
        target
    } else {
        next
    }
}

fn smooth_zoom(current: f32, target: f32, factor: f32) -> f32 {
    let next = current + (target - current) * factor.clamp(0.0, 1.0);
    if (next - target).abs() <= 0.0001 {
        target
    } else {
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_position_lerps_clamps_and_snaps() {
        let target = Vec3::new(10.0, 0.0, 0.0);
        assert_eq!(
            smooth_position(Vec3::ZERO, target, 0.5),
            Vec3::new(5.0, 0.0, 0.0)
        );
        // Factors are clamped to [0, 1].
        assert_eq!(smooth_position(Vec3::ZERO, target, 2.0), target);
        assert_eq!(smooth_position(Vec3::ZERO, target, -1.0), Vec3::ZERO);
        // Within 0.01 of the target the value snaps exactly.
        assert_eq!(
            smooth_position(Vec3::new(9.995, 0.0, 0.0), target, 0.1),
            target
        );
    }

    #[test]
    fn smooth_zoom_lerps_clamps_and_snaps() {
        assert_eq!(smooth_zoom(1.0, 3.0, 0.5), 2.0);
        assert_eq!(smooth_zoom(1.0, 3.0, 2.0), 3.0);
        assert_eq!(smooth_zoom(1.0, 3.0, -1.0), 1.0);
        // Within 0.0001 of the target the value snaps exactly.
        assert_eq!(smooth_zoom(2.999_95, 3.0, 0.5), 3.0);
    }

    #[test]
    fn is_pointer_over_ui_checks_canvas_rect() {
        let mut ctx = egui::Context::default();
        let canvas = Some(Rect::from_corners(Vec2::ZERO, Vec2::new(100.0, 100.0)));

        assert!(!is_pointer_over_ui(
            &mut ctx,
            canvas,
            Some(Vec2::new(50.0, 50.0))
        ));
        assert!(is_pointer_over_ui(
            &mut ctx,
            canvas,
            Some(Vec2::new(150.0, 50.0))
        ));
        // Without a canvas rect only egui's own pointer state matters.
        assert!(!is_pointer_over_ui(
            &mut ctx,
            None,
            Some(Vec2::new(150.0, 50.0))
        ));
    }

    #[test]
    fn viewer_mode_pans_on_left_drag_but_ignores_ui_presses() {
        let mut controller = CameraController::default();
        controller.on_mouse_button(
            MouseButton::Left,
            ButtonState::Pressed,
            false,
            true,
            Some(Vec2::new(10.0, 10.0)),
        );
        assert_eq!(controller.drag_button, None);
        controller.on_cursor_moved(Vec2::new(20.0, 10.0));
        assert_eq!(controller.target_position, Vec3::ZERO);

        controller.on_mouse_button(
            MouseButton::Middle,
            ButtonState::Pressed,
            false,
            false,
            Some(Vec2::new(10.0, 10.0)),
        );
        assert_eq!(controller.drag_button, None);

        controller.on_mouse_button(
            MouseButton::Left,
            ButtonState::Pressed,
            false,
            false,
            Some(Vec2::new(10.0, 10.0)),
        );
        assert_eq!(controller.drag_button, Some(MouseButton::Left));
        controller.on_cursor_moved(Vec2::new(20.0, 15.0));
        assert_eq!(controller.target_position, Vec3::new(-10.0, 5.0, 0.0));

        controller.on_mouse_button(MouseButton::Left, ButtonState::Released, false, false, None);
        assert_eq!(controller.drag_button, None);
        controller.on_cursor_moved(Vec2::new(30.0, 15.0));
        assert_eq!(controller.target_position, Vec3::new(-10.0, 5.0, 0.0));
    }

    #[test]
    fn editor_mode_pans_with_middle_and_ignores_unrelated_release() {
        let mut controller = CameraController {
            editor_mode: true,
            ..CameraController::default()
        };
        controller.on_mouse_button(
            MouseButton::Middle,
            ButtonState::Pressed,
            false,
            false,
            Some(Vec2::ZERO),
        );
        assert_eq!(controller.drag_button, Some(MouseButton::Middle));

        // Releasing an unrelated button must not cancel the active drag.
        controller.on_mouse_button(MouseButton::Left, ButtonState::Released, false, false, None);
        assert_eq!(controller.drag_button, Some(MouseButton::Middle));
        controller.on_cursor_moved(Vec2::new(5.0, -2.0));
        assert_eq!(controller.target_position, Vec3::new(-5.0, -2.0, 0.0));

        controller.on_mouse_button(
            MouseButton::Middle,
            ButtonState::Released,
            false,
            false,
            None,
        );
        assert_eq!(controller.drag_button, None);

        controller.on_mouse_button(
            MouseButton::Right,
            ButtonState::Pressed,
            false,
            false,
            Some(Vec2::ZERO),
        );
        assert_eq!(controller.drag_button, Some(MouseButton::Right));
        controller.on_mouse_button(
            MouseButton::Right,
            ButtonState::Released,
            false,
            false,
            None,
        );

        controller.on_mouse_button(
            MouseButton::Left,
            ButtonState::Pressed,
            false,
            false,
            Some(Vec2::ZERO),
        );
        assert_eq!(controller.drag_button, None);
        controller.on_mouse_button(
            MouseButton::Left,
            ButtonState::Pressed,
            true,
            false,
            Some(Vec2::ZERO),
        );
        assert_eq!(controller.drag_button, Some(MouseButton::Left));
    }

    #[test]
    fn keyboard_pan_normalizes_diagonal_and_scales_with_zoom() {
        let mut controller = CameraController {
            editor_mode: true,
            current_zoom: 2.0,
            ..CameraController::default()
        };
        controller.on_keyboard_pan(Vec2::new(1.0, 0.0), 0.5);
        assert!((controller.target_position.x - 600.0).abs() < 1e-4);
        assert_eq!(controller.target_position.y, 0.0);

        let before = controller.target_position;
        controller.on_keyboard_pan(Vec2::new(1.0, 1.0), 0.5);
        let after = controller.target_position;
        let delta = after - before;
        let expected = 600.0 / 2.0_f32.sqrt();
        assert!((delta.x - expected).abs() < 1e-3);
        assert!((delta.y - expected).abs() < 1e-3);
        controller.on_keyboard_pan(Vec2::ZERO, 1.0);
        assert_eq!(controller.target_position, after);

        let mut viewer = CameraController::default();
        viewer.on_keyboard_pan(Vec2::new(1.0, 0.0), 1.0);
        assert_eq!(viewer.target_position, Vec3::ZERO);
    }

    #[test]
    fn scroll_updates_and_clamps_zoom_per_mode_and_unit() {
        let mut viewer = CameraController::default();
        viewer.on_scroll(-10.0, MouseScrollUnit::Line);
        assert!((viewer.target_zoom - 3.5).abs() < 1e-6);
        viewer.on_scroll(100.0, MouseScrollUnit::Pixel);
        assert!((viewer.target_zoom - 1.9375).abs() < 1e-6);
        viewer.on_scroll(100.0, MouseScrollUnit::Line);
        assert_eq!(viewer.target_zoom, 1.0);

        let mut editor = CameraController {
            editor_mode: true,
            target_zoom: 0.5,
            ..CameraController::default()
        };
        editor.on_scroll(100.0, MouseScrollUnit::Line);
        assert_eq!(editor.target_zoom, 0.25);
        editor.on_scroll(-1000.0, MouseScrollUnit::Line);
        assert_eq!(editor.target_zoom, 20.0);
    }
}
