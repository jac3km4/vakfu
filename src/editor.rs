use std::time::Duration;

use bevy::camera::visibility::RenderLayers;
use bevy::ecs::system::SystemParam;
use bevy::input::ButtonState;
use bevy::input::mouse::MouseButtonInput;
use bevy::prelude::*;
use bevy::sprite::Anchor;
use bevy_egui::egui::{self, Color32, Pos2, Rect as EguiRect, Sense, Vec2 as EguiVec2};
use bevy_egui::{EguiContexts, EguiTextureHandle, PrimaryEguiContext};
use hashbrown::HashMap;
use rstar::RTreeObject;

use crate::assets::{
    DayLightTable, LightingState, MapSpriteDefinition, iso_cell_diamond, iso_to_screen,
    screen_to_iso, sprite_screen_position,
};
use crate::camera::{
    CameraController, EguiInputState, MainCamera, OVERLAY_LAYER, egui_input_state,
};
use crate::render::{
    ChangeMapEvent, GroupVisibilityState, MapCatalog, MapRenderer, MapSprite, Renderable,
    RenderableSpec, first_frame_uv_rect, premultiplied_tint,
};
use crate::settings::{MapViewSettings, lighting_controls_ui, map_selector_ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditorTool {
    #[default]
    Select,
    Place,
    Eyedropper,
    Erase,
}

impl EditorTool {
    fn label(self) -> &'static str {
        match self {
            Self::Select => "Select [V]",
            Self::Place => "Place [B]",
            Self::Eyedropper => "Pick [I]",
            Self::Erase => "Erase [E]",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Select => {
                "Click: Select | Drag: Move | [/]: Adjust Z | Del: Delete | Alt+Click: Pick | Mid/Right-Drag: Pan"
            }
            Self::Place => {
                "Click/Drag: Place | [/]: Adjust Z | Alt+Click: Pick | Mid/Right-Drag: Pan"
            }
            Self::Eyedropper => "Click element: Sample sprite, layer & tint | Mid/Right-Drag: Pan",
            Self::Erase => "Click/Drag element: Erase | Mid/Right-Drag: Pan",
        }
    }
}

#[derive(Debug, Clone)]
pub enum EditAction {
    Place(Renderable),
    Remove(Renderable),
    Replace {
        before: Renderable,
        after: Renderable,
    },
}

#[derive(Debug, Default)]
pub struct EditorHistory {
    undo_stack: Vec<EditAction>,
    redo_stack: Vec<EditAction>,
}

impl EditorHistory {
    pub fn push(&mut self, action: EditAction) {
        self.undo_stack.push(action);
        self.redo_stack.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo_stack.len()
    }

    pub fn clear(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    pub fn undo(&mut self, renderer: &mut MapRenderer) -> Option<u64> {
        let action = self.undo_stack.pop()?;
        let focus_uid = match &action {
            EditAction::Place(elem) => {
                renderer.remove_element(elem.uid);
                None
            }
            EditAction::Remove(elem) => {
                let uid = elem.uid;
                renderer.insert_element(elem.clone());
                Some(uid)
            }
            EditAction::Replace { before, .. } => {
                let uid = before.uid;
                renderer.update_element(before.clone());
                Some(uid)
            }
        };
        self.redo_stack.push(action);
        focus_uid
    }

    pub fn redo(&mut self, renderer: &mut MapRenderer) -> Option<u64> {
        let action = self.redo_stack.pop()?;
        let focus_uid = match &action {
            EditAction::Place(elem) => {
                let uid = elem.uid;
                renderer.insert_element(elem.clone());
                Some(uid)
            }
            EditAction::Remove(elem) => {
                renderer.remove_element(elem.uid);
                None
            }
            EditAction::Replace { after, .. } => {
                let uid = after.uid;
                renderer.update_element(after.clone());
                Some(uid)
            }
        };
        self.undo_stack.push(action);
        focus_uid
    }
}

#[derive(Debug, Clone)]
pub struct BrushSettings {
    pub definition_id: Option<i32>,
    pub snap_to_surface: bool,
    pub target_z: i16,
    pub height: u8,
    pub altitude_order: u8,
    pub layer: u8,
    pub group: i32,
    pub color: [f32; 4],
}

impl Default for BrushSettings {
    fn default() -> Self {
        Self {
            definition_id: None,
            snap_to_surface: true,
            target_z: 0,
            height: 0,
            altitude_order: 0,
            layer: 0,
            group: 0,
            color: [1.0, 1.0, 1.0, 1.0],
        }
    }
}

#[derive(Debug, Clone)]
struct DragState {
    uid: u64,
    before: Renderable,
    cell_offset: (i32, i32),
    /// Cell the element is being dragged over. Committed to the R* tree on release.
    current_cell: (i32, i32),
}

#[derive(Resource)]
pub struct EditorState {
    pub tool: EditorTool,
    pub selected_uid: Option<u64>,
    drag_state: Option<DragState>,
    painting_active: bool,
    last_painted_cell: Option<(i32, i32)>,
    erasing_active: bool,
    pub brush: BrushSettings,
    pub hovered_surface_z: i16,
    pub show_grid: bool,
    pub hovered_cell: Option<(i32, i32)>,
    pub hovered_world: Option<Vec2>,
    pub palette_page: usize,
    pub palette_only_used: bool,
    sorted_sprite_ids: Vec<i32>,
    pub map_search: String,
    /// Egui texture ids by TGAM texture id; the image handles live in
    /// [`MapRenderer::sprite_assets`].
    egui_textures: HashMap<i32, egui::TextureId>,
    ghost_entity: Option<Entity>,
    ghost_def_id: Option<i32>,
    pub history: EditorHistory,
    /// Element state captured when an inspector drag/focus edit begins.
    inspector_before: Option<Renderable>,
    /// Whether the Tint color picker popup was open on the previous frame.
    tint_popup_open: bool,
    last_map_id: Option<i32>,
}

impl Default for EditorState {
    fn default() -> Self {
        Self {
            tool: EditorTool::Select,
            selected_uid: None,
            drag_state: None,
            painting_active: false,
            last_painted_cell: None,
            erasing_active: false,
            brush: BrushSettings::default(),
            hovered_surface_z: 0,
            show_grid: true,
            hovered_cell: None,
            hovered_world: None,
            palette_page: 0,
            palette_only_used: true,
            sorted_sprite_ids: Vec::new(),
            map_search: String::new(),
            egui_textures: HashMap::new(),
            ghost_entity: None,
            ghost_def_id: None,
            history: EditorHistory::default(),
            inspector_before: None,
            tint_popup_open: false,
            last_map_id: None,
        }
    }
}

impl EditorState {
    pub fn effective_brush_z(&self) -> i16 {
        if self.brush.snap_to_surface {
            self.hovered_surface_z.saturating_add(self.brush.target_z)
        } else {
            self.brush.target_z
        }
    }

    /// Selects `uid` after committing any in-progress inspector edit.
    pub fn set_selected(&mut self, uid: Option<u64>, renderer: &MapRenderer) {
        self.finish_inspector_edit(renderer);
        self.tint_popup_open = false;
        self.selected_uid = uid;
    }

    /// Records a finished inspector edit session as one undoable replacement.
    pub fn finish_inspector_edit(&mut self, renderer: &MapRenderer) {
        let Some(before) = self.inspector_before.take() else {
            return;
        };
        if self.selected_uid != Some(before.uid) {
            return;
        }
        let Some(after) = renderer.get_element(before.uid).cloned() else {
            return;
        };
        if !after.same_state(&before) {
            self.history.push(EditAction::Replace { before, after });
        }
    }

    /// Clears transient map state and initializes the brush for a new map.
    pub fn reset_for_map(&mut self, map_id: i32, renderer: &MapRenderer) {
        self.last_map_id = Some(map_id);
        self.selected_uid = None;
        self.inspector_before = None;
        self.tint_popup_open = false;
        self.drag_state = None;
        self.painting_active = false;
        self.last_painted_cell = None;
        self.erasing_active = false;
        self.history.clear();
        // Image handles now live in the new renderer's cache; drop the egui
        // ids so switching through maps does not accumulate textures.
        self.egui_textures.clear();
        let ground_z = renderer.default_ground_z();
        self.hovered_surface_z = ground_z;
        if !self.brush.snap_to_surface {
            self.brush.target_z = ground_z;
        }
        if self.brush.definition_id.is_none()
            && let Some(&first_def) = renderer.used_definitions().first()
        {
            self.brush.definition_id = Some(first_def);
        }
    }

    /// Cancels an in-progress drag, restoring pointer ownership to the renderer.
    pub fn cancel_active_drag(&mut self, renderer: &mut MapRenderer) {
        self.drag_state = None;
        renderer.dragged_entity = None;
    }

    pub fn undo(&mut self, renderer: &mut MapRenderer) {
        self.finish_inspector_edit(renderer);
        self.cancel_active_drag(renderer);
        if self.history.can_undo() {
            let selected = self.history.undo(renderer);
            self.set_selected(selected, renderer);
        }
    }

    pub fn redo(&mut self, renderer: &mut MapRenderer) {
        self.finish_inspector_edit(renderer);
        self.cancel_active_drag(renderer);
        if self.history.can_redo() {
            let selected = self.history.redo(renderer);
            self.set_selected(selected, renderer);
        }
    }

    /// Removes `uid` and records an undoable action, committing any pending
    /// inspector edit first.
    pub fn erase_element(&mut self, renderer: &mut MapRenderer, uid: u64) {
        self.finish_inspector_edit(renderer);
        self.cancel_active_drag(renderer);
        if let Some(removed) = renderer.remove_element(uid) {
            self.history.push(EditAction::Remove(removed));
        }
        if self.selected_uid == Some(uid) {
            self.set_selected(None, renderer);
        }
    }

    /// Removes the selected element and records an undoable action.
    pub fn delete_selected(&mut self, renderer: &mut MapRenderer) {
        let Some(uid) = self.selected_uid else {
            return;
        };
        self.finish_inspector_edit(renderer);
        self.cancel_active_drag(renderer);
        if let Some(removed) = renderer.remove_element(uid) {
            self.history.push(EditAction::Remove(removed));
        }
        self.set_selected(None, renderer);
    }

    /// Duplicates the selected element one cell to the right.
    pub fn duplicate_selected(&mut self, renderer: &mut MapRenderer, lighting: &LightingState) {
        let Some(uid) = self.selected_uid else {
            return;
        };
        self.finish_inspector_edit(renderer);
        self.cancel_active_drag(renderer);
        let Some(mut dup) = renderer.get_element(uid).cloned() else {
            return;
        };
        dup.uid = renderer.allocate_uid();
        dup.cell_x += 1;
        dup.id = None;
        dup.recompute_position(renderer);
        dup.retint(lighting);
        self.set_selected(Some(dup.uid), renderer);
        renderer.insert_element(dup.clone());
        self.history.push(EditAction::Place(dup));
    }

    /// Moves the selected element to the front or back of its Z stack.
    pub fn reorder_selected_z(&mut self, renderer: &mut MapRenderer, to_front: bool) {
        let Some(uid) = self.selected_uid else {
            return;
        };
        self.finish_inspector_edit(renderer);
        self.cancel_active_drag(renderer);
        let Some(before) = renderer.get_element(uid).cloned() else {
            return;
        };
        let mut after = before.clone();
        after.position.z = if to_front {
            renderer.frontmost_z_for(after.envelope(), Some(uid))
        } else {
            renderer.backmost_z_for(after.envelope(), Some(uid))
        };
        renderer.update_element(after.clone());
        self.history.push(EditAction::Replace { before, after });
    }

    /// Adjusts the selected element's Z in Select mode, or the brush Z otherwise.
    pub fn nudge_z(&mut self, renderer: &mut MapRenderer, lighting: &LightingState, delta: i16) {
        if self.tool == EditorTool::Select
            && let Some(uid) = self.selected_uid
        {
            self.finish_inspector_edit(renderer);
            self.cancel_active_drag(renderer);
            if let Some(before) = renderer.get_element(uid).cloned() {
                let mut after = before.clone();
                after.cell_z = after.cell_z.saturating_add(delta);
                after.recompute_position(renderer);
                after.retint(lighting);
                renderer.update_element(after.clone());
                self.history.push(EditAction::Replace { before, after });
                return;
            }
        }
        self.brush.target_z = self.brush.target_z.saturating_add(delta);
    }

    /// Copies a picked element's appearance and placement into the brush.
    pub fn apply_eyedropper(&mut self, picked: &Renderable) {
        self.brush.definition_id = Some(picked.definition_id);
        if self.brush.snap_to_surface {
            self.hovered_surface_z = picked.cell_z;
            self.brush.target_z = 0;
        } else {
            self.brush.target_z = picked.cell_z;
        }
        self.brush.height = picked.height;
        self.brush.altitude_order = picked.altitude_order;
        self.brush.layer = picked.layer;
        self.brush.group = picked.group;
        self.brush.color = [
            picked.color.red,
            picked.color.green,
            picked.color.blue,
            picked.color.alpha,
        ];
        self.tool = EditorTool::Place;
    }

    /// Commits a finished element drag to the spatial index and undo history.
    pub fn commit_drag(&mut self, renderer: &mut MapRenderer, lighting: &LightingState) {
        renderer.dragged_entity = None;
        let Some(drag) = self.drag_state.take() else {
            return;
        };
        self.finish_inspector_edit(renderer);
        if drag.current_cell == (drag.before.cell_x, drag.before.cell_y) {
            return;
        }
        let Some(before) = renderer.get_element(drag.uid).cloned() else {
            return;
        };
        let mut after = before.clone();
        after.cell_x = drag.current_cell.0;
        after.cell_y = drag.current_cell.1;
        after.recompute_position(renderer);
        after.retint(lighting);
        renderer.update_element(after.clone());
        self.history.push(EditAction::Replace { before, after });
    }

    fn get_or_register_texture(
        &mut self,
        def: &MapSpriteDefinition,
        renderer: &mut MapRenderer,
        assets: &AssetServer,
        atlas_layouts: &mut Assets<TextureAtlasLayout>,
        contexts: &mut EguiContexts<'_, '_>,
    ) -> egui::TextureId {
        let texture_id = def.texture_id();
        if let Some(&tex_id) = self.egui_textures.get(&texture_id) {
            return tex_id;
        }
        let (handle, _) = renderer.sprite_asset(def, assets, atlas_layouts);
        let tex_id = contexts.add_image(EguiTextureHandle::Weak(handle.id()));
        self.egui_textures.insert(texture_id, tex_id);
        tex_id
    }
}

#[derive(SystemParam)]
pub struct EditorUiParams<'w, 's> {
    contexts: EguiContexts<'w, 's>,
    assets: Res<'w, AssetServer>,
    atlas_layouts: ResMut<'w, Assets<TextureAtlasLayout>>,
    settings: ResMut<'w, MapViewSettings>,
    catalog: Res<'w, MapCatalog>,
    groups: Res<'w, GroupVisibilityState>,
    day_light: Res<'w, DayLightTable>,
    renderer: ResMut<'w, MapRenderer>,
    camera_controller: ResMut<'w, CameraController>,
    editor: ResMut<'w, EditorState>,
    change_map: MessageWriter<'w, ChangeMapEvent>,
}

#[derive(Debug, Default)]
struct ToolbarActions {
    undo: bool,
    redo: bool,
    reset_camera: bool,
}

#[derive(Debug, Default)]
struct InspectorActions {
    bring_front: bool,
    send_back: bool,
    duplicate: bool,
    delete: bool,
}

pub fn editor_ui_system(params: EditorUiParams<'_, '_>) -> Result {
    let EditorUiParams {
        mut contexts,
        assets,
        mut atlas_layouts,
        mut settings,
        catalog,
        groups,
        day_light,
        mut renderer,
        mut camera_controller,
        mut editor,
        mut change_map,
    } = params;
    if editor.last_map_id != Some(catalog.current_map_id) {
        editor.reset_for_map(catalog.current_map_id, &renderer);
    }

    let mut edited_settings = settings.clone();
    let ctx = contexts.ctx_mut()?.clone();
    let mut viewport_ui = egui::Ui::new(
        ctx.clone(),
        "editor_viewport".into(),
        egui::UiBuilder::new()
            .layer_id(egui::LayerId::background())
            .max_rect(ctx.viewport_rect()),
    );

    let toolbar = top_bar_ui(
        &mut viewport_ui,
        &mut editor,
        &mut edited_settings,
        &catalog,
        &day_light,
        &mut change_map,
    );
    status_bar_ui(
        &mut viewport_ui,
        &editor,
        &edited_settings,
        &groups,
        &renderer,
        &camera_controller,
    );
    palette_panel_ui(
        &mut viewport_ui,
        &mut editor,
        &mut renderer,
        &mut edited_settings,
        &catalog,
        &groups,
        &assets,
        &mut atlas_layouts,
        &mut contexts,
    );
    let inspector = inspector_panel_ui(
        &mut viewport_ui,
        &mut editor,
        &mut renderer,
        &catalog,
        &edited_settings.lighting,
    );

    let avail = viewport_ui.available_rect_before_wrap();
    camera_controller.canvas_rect = Some(Rect::from_corners(
        Vec2::new(avail.min.x, avail.min.y),
        Vec2::new(avail.max.x, avail.max.y),
    ));

    if toolbar.undo {
        editor.undo(&mut renderer);
    }
    if toolbar.redo {
        editor.redo(&mut renderer);
    }
    if toolbar.reset_camera {
        let center = renderer.center();
        camera_controller.target_position = Vec3::new(center.x, center.y, 0.0);
        camera_controller.target_zoom = 1.0;
    }
    if inspector.bring_front {
        editor.reorder_selected_z(&mut renderer, true);
    }
    if inspector.send_back {
        editor.reorder_selected_z(&mut renderer, false);
    }
    if inspector.duplicate {
        editor.duplicate_selected(&mut renderer, &edited_settings.lighting);
    }
    if inspector.delete {
        editor.delete_selected(&mut renderer);
    }

    settings.set_if_neq(edited_settings);
    Ok(())
}

fn top_bar_ui(
    viewport_ui: &mut egui::Ui,
    editor: &mut EditorState,
    settings: &mut MapViewSettings,
    catalog: &MapCatalog,
    day_light: &DayLightTable,
    change_map: &mut MessageWriter<'_, ChangeMapEvent>,
) -> ToolbarActions {
    let mut actions = ToolbarActions::default();
    egui::Panel::top("editor_top_bar").show(viewport_ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.strong("vakfu editor");
            ui.separator();

            for tool in [
                EditorTool::Select,
                EditorTool::Place,
                EditorTool::Eyedropper,
                EditorTool::Erase,
            ] {
                let selected = editor.tool == tool;
                if ui.selectable_label(selected, tool.label()).clicked() {
                    editor.tool = tool;
                }
            }

            ui.separator();
            if ui
                .add_enabled(editor.history.can_undo(), egui::Button::new("↶ Undo"))
                .on_hover_text("Ctrl+Z")
                .clicked()
            {
                actions.undo = true;
            }
            if ui
                .add_enabled(editor.history.can_redo(), egui::Button::new("↷ Redo"))
                .on_hover_text("Ctrl+Shift+Z / Ctrl+Y")
                .clicked()
            {
                actions.redo = true;
            }

            ui.separator();
            ui.label("Map:");
            map_selector_ui(
                ui,
                "editor_map_selector",
                catalog,
                &mut editor.map_search,
                change_map,
            );

            ui.separator();
            ui.checkbox(&mut editor.show_grid, "Grid");
            ui.checkbox(&mut settings.enable_light, "Light");
            ui.menu_button("☀", |ui| {
                lighting_controls_ui(ui, settings, day_light);
            });
            if ui.button("Center").clicked() {
                actions.reset_camera = true;
            }
        });
    });
    actions
}

fn status_bar_ui(
    viewport_ui: &mut egui::Ui,
    editor: &EditorState,
    settings: &MapViewSettings,
    groups: &GroupVisibilityState,
    renderer: &MapRenderer,
    camera_controller: &CameraController,
) {
    egui::Panel::bottom("editor_status_bar").show(viewport_ui, |ui| {
        ui.horizontal(|ui| {
            if let Some((cx, cy)) = editor.hovered_cell {
                ui.monospace(format!("Cell: ({cx}, {cy})"));
            } else {
                ui.monospace("Cell: (--, --)");
            }
            ui.separator();
            ui.monospace(format!("Z: {}", editor.effective_brush_z()));
            ui.separator();
            let (group, group_mode) = if settings.group_filter_on {
                (settings.group, "filter")
            } else if settings.auto_group_visibility && groups.0.is_some() {
                (renderer.active_camera_group(), "auto")
            } else {
                (renderer.active_camera_group(), "all")
            };
            ui.monospace(format!("Group: G{group} ({group_mode})"));
            ui.separator();
            ui.monospace(format!(
                "Zoom: {:.0}%",
                (1.0 / camera_controller.current_zoom) * 100.0
            ));
            ui.separator();
            ui.monospace(format!("Elements: {}", renderer.element_count()));
            ui.separator();
            ui.label(editor.tool.hint());
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn palette_panel_ui(
    viewport_ui: &mut egui::Ui,
    editor: &mut EditorState,
    renderer: &mut MapRenderer,
    settings: &mut MapViewSettings,
    catalog: &MapCatalog,
    groups: &GroupVisibilityState,
    assets: &AssetServer,
    atlas_layouts: &mut Assets<TextureAtlasLayout>,
    contexts: &mut EguiContexts<'_, '_>,
) {
    // Left Dock: Sprite Palette, Layers & Groups
    const PALETTE_TILE_SIZE: f32 = 36.0;
    const PALETTE_TILE_SPACING: f32 = 4.0;
    const PALETTE_TILE_PAD: f32 = 3.0;
    const PALETTE_MIN_COLS: usize = 4;
    const PALETTE_DEFAULT_COLS: usize = 5;

    let palette_grid_width = |cols: usize| -> f32 {
        cols as f32 * PALETTE_TILE_SIZE + cols.saturating_sub(1) as f32 * PALETTE_TILE_SPACING
    };
    let palette_panel_id = egui::Id::new("editor_palette_panel");
    let panel_margin_x = viewport_ui.style().spacing.window_margin.sum().x;
    let scroll_margin_x = viewport_ui.style().spacing.scroll.bar_width
        + viewport_ui.style().spacing.scroll.bar_inner_margin
        + viewport_ui.style().spacing.scroll.bar_outer_margin;
    let min_panel_width = palette_grid_width(PALETTE_MIN_COLS) + panel_margin_x + scroll_margin_x;
    let default_panel_width =
        palette_grid_width(PALETTE_DEFAULT_COLS) + panel_margin_x + scroll_margin_x;

    let panel_resp = egui::Panel::left(palette_panel_id)
        .default_size(default_panel_width)
        .min_size(min_panel_width)
        .resizable(true)
        .show(viewport_ui, |ui| {
            ui.heading("Layers");
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(!settings.layer_filter_on, "All")
                    .clicked()
                {
                    settings.layer_filter_on = false;
                }
                for &layer in renderer.available_layers() {
                    let active = settings.layer_filter_on && settings.layer == layer;
                    if ui.selectable_label(active, format!("L{layer}")).clicked() {
                        settings.layer_filter_on = true;
                        settings.layer = layer;
                        editor.brush.layer = layer;
                    }
                }
            });

            ui.separator();
            ui.heading("Groups");
            ui.horizontal_wrapped(|ui| {
                let has_groups = groups.0.is_some();
                let all_active =
                    !settings.group_filter_on && (!has_groups || !settings.auto_group_visibility);
                if ui.selectable_label(all_active, "All").clicked() {
                    settings.group_filter_on = false;
                    settings.auto_group_visibility = false;
                }
                let auto_active = !settings.group_filter_on && settings.auto_group_visibility;
                let auto_label = format!("Auto (G{})", renderer.active_camera_group());
                if ui
                    .add_enabled(
                        has_groups,
                        egui::Button::selectable(auto_active, auto_label),
                    )
                    .on_disabled_hover_text("This map has no groups.lib metadata")
                    .clicked()
                {
                    settings.group_filter_on = false;
                    settings.auto_group_visibility = true;
                }
                for &group in renderer.available_groups() {
                    let active = settings.group_filter_on && settings.group == group;
                    if ui.selectable_label(active, format!("G{group}")).clicked() {
                        settings.group_filter_on = true;
                        settings.group = group;
                        editor.brush.group = group;
                    }
                }
            });

            ui.separator();
            ui.heading("Sprite Palette");
            if ui
                .checkbox(&mut editor.palette_only_used, "Used in current map")
                .changed()
            {
                editor.palette_page = 0;
            }

            const PALETTE_PAGE_SIZE: usize = 200;
            if !editor.palette_only_used && editor.sorted_sprite_ids.len() != catalog.sprites.len()
            {
                let mut ids: Vec<i32> = catalog.sprites.iter().map(|(&id, _)| id).collect();
                ids.sort_unstable();
                editor.sorted_sprite_ids = ids;
            }

            let total_sprites = if editor.palette_only_used {
                renderer.used_definitions().len()
            } else {
                editor.sorted_sprite_ids.len()
            };
            let total_pages = total_sprites.div_ceil(PALETTE_PAGE_SIZE).max(1);
            editor.palette_page = editor.palette_page.min(total_pages - 1);
            let start = editor.palette_page * PALETTE_PAGE_SIZE;
            let end = (start + PALETTE_PAGE_SIZE).min(total_sprites);
            let palette_only_used = editor.palette_only_used;

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(editor.palette_page > 0, egui::Button::new("◀").small())
                    .clicked()
                {
                    editor.palette_page -= 1;
                }
                ui.label(
                    egui::RichText::new(format!(
                        "Page {}/{} ({total_sprites})",
                        editor.palette_page + 1,
                        total_pages
                    ))
                    .small()
                    .weak(),
                );
                if ui
                    .add_enabled(
                        editor.palette_page + 1 < total_pages,
                        egui::Button::new("▶").small(),
                    )
                    .clicked()
                {
                    editor.palette_page += 1;
                }
            });

            let mut actual_grid_avail = 0.0_f32;
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = EguiVec2::splat(PALETTE_TILE_SPACING);
                    let avail = ui.available_width();
                    actual_grid_avail = avail;
                    let cols = (((avail + PALETTE_TILE_SPACING)
                        / (PALETTE_TILE_SIZE + PALETTE_TILE_SPACING))
                        .floor() as usize)
                        .max(PALETTE_MIN_COLS);

                    let mut row_start = start;
                    while row_start < end {
                        let row_end = (row_start + cols).min(end);
                        ui.horizontal(|ui| {
                            for idx in row_start..row_end {
                                let def_id = if palette_only_used {
                                    renderer.used_definitions()[idx]
                                } else {
                                    editor.sorted_sprite_ids[idx]
                                };
                                let Some(def) = catalog.sprites.get(def_id) else {
                                    continue;
                                };
                                let tex_id = editor.get_or_register_texture(
                                    def,
                                    renderer,
                                    assets,
                                    atlas_layouts,
                                    contexts,
                                );
                                let is_selected = editor.brush.definition_id == Some(def_id);

                                let (rect, response) = ui.allocate_exact_size(
                                    EguiVec2::splat(PALETTE_TILE_SIZE),
                                    Sense::click(),
                                );

                                let bg = if is_selected {
                                    Color32::from_rgb(55, 95, 145)
                                } else if response.hovered() {
                                    Color32::from_rgb(50, 54, 62)
                                } else {
                                    Color32::from_rgb(34, 37, 42)
                                };
                                ui.painter().rect_filled(rect, 4.0, bg);
                                if is_selected {
                                    ui.painter().rect_stroke(
                                        rect,
                                        4.0,
                                        egui::Stroke::new(1.5, Color32::LIGHT_BLUE),
                                        egui::StrokeKind::Inside,
                                    );
                                }

                                let inner = rect.shrink(PALETTE_TILE_PAD);
                                let (dw, dh) = def.texture_size();
                                let aspect = if dh > 0 {
                                    f32::from(dw) / f32::from(dh)
                                } else {
                                    1.0
                                };
                                let (img_w, img_h) = if aspect >= 1.0 {
                                    (inner.width(), inner.width() / aspect)
                                } else {
                                    (inner.height() * aspect, inner.height())
                                };
                                let img_rect = EguiRect::from_center_size(
                                    inner.center(),
                                    EguiVec2::new(img_w, img_h),
                                );

                                let (min_uv, max_uv) = first_frame_uv_rect(def);
                                let uv = EguiRect::from_min_max(
                                    Pos2::new(min_uv[0], min_uv[1]),
                                    Pos2::new(max_uv[0], max_uv[1]),
                                );

                                ui.painter().image(tex_id, img_rect, uv, Color32::WHITE);

                                if response.clicked() {
                                    editor.brush.definition_id = Some(def_id);
                                    editor.tool = EditorTool::Place;
                                }
                                response.on_hover_text(format!(
                                    "Def #{def_id}\nTexture #{}\n{}x{}",
                                    def.texture_id(),
                                    dw,
                                    dh
                                ));
                            }
                        });
                        row_start = row_end;
                    }
                });
            actual_grid_avail
        });

    if !viewport_ui.ctx().input(|i| i.pointer.any_down()) {
        let actual_grid_avail = panel_resp.inner;
        let overhead = (panel_resp.response.rect.width() - actual_grid_avail).max(0.0);
        let snapped_cols = (((actual_grid_avail + PALETTE_TILE_SPACING)
            / (PALETTE_TILE_SIZE + PALETTE_TILE_SPACING))
            .round() as usize)
            .max(PALETTE_MIN_COLS);
        let snapped_width = palette_grid_width(snapped_cols) + overhead;
        if (panel_resp.response.rect.width() - snapped_width).abs() > 0.5
            && let Some(mut state) =
                egui::panel::PanelState::load(viewport_ui.ctx(), palette_panel_id)
        {
            state.outer_rect.set_width(snapped_width);
            viewport_ui
                .ctx()
                .data_mut(|d| d.insert_persisted(palette_panel_id, state));
        }
    }
}

fn inspector_panel_ui(
    viewport_ui: &mut egui::Ui,
    editor: &mut EditorState,
    renderer: &mut MapRenderer,
    catalog: &MapCatalog,
    lighting: &LightingState,
) -> InspectorActions {
    let mut actions = InspectorActions::default();
    egui::Panel::right("editor_inspector_panel")
        .default_size(250.0)
        .resizable(true)
        .show(viewport_ui, |ui| {
            if let Some(selected_uid) = editor.selected_uid
                && let Some(elem) = renderer.get_element(selected_uid).cloned()
            {
                ui.heading(format!("Element #{}", elem.uid));
                ui.label(format!("Definition: {}", elem.definition_id));
                ui.label(format!("Texture: {}", elem.texture_id));

                if let Some(def) = catalog.sprites.get(elem.definition_id) {
                    let flags = def.flags();
                    ui.horizontal_wrapped(|ui| {
                        if flags.is_walkable() {
                            ui.small("Walkable");
                        }
                        if flags.is_flip() {
                            ui.small("Flipped");
                        }
                        if flags.slope() > 0 {
                            ui.small(format!("Slope:{}", flags.slope()));
                        }
                    });
                }

                ui.separator();
                let mut edited = elem.clone();
                let mut changed = false;
                let mut edit_started = false;
                let mut edit_finished = false;

                egui::Grid::new("element_inspector_grid")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        let mut track_row =
                            |ui: &mut egui::Ui, label: &str, widget: egui::DragValue<'_>| {
                                ui.label(label);
                                let response = ui.add(widget);
                                changed |= response.changed();
                                edit_started |= response.drag_started() || response.gained_focus();
                                edit_finished |= response.drag_stopped() || response.lost_focus();
                                ui.end_row();
                            };

                        track_row(
                            ui,
                            "Cell X",
                            egui::DragValue::new(&mut edited.cell_x).speed(0.2),
                        );
                        track_row(
                            ui,
                            "Cell Y",
                            egui::DragValue::new(&mut edited.cell_y).speed(0.2),
                        );
                        track_row(
                            ui,
                            "Cell Z",
                            egui::DragValue::new(&mut edited.cell_z).speed(0.2),
                        );
                        track_row(
                            ui,
                            "Height",
                            egui::DragValue::new(&mut edited.height).speed(0.2),
                        );
                        track_row(
                            ui,
                            "Alt Order",
                            egui::DragValue::new(&mut edited.altitude_order).speed(0.2),
                        );
                        track_row(
                            ui,
                            "Layer",
                            egui::DragValue::new(&mut edited.layer).range(0..=127),
                        );
                        track_row(ui, "Group", egui::DragValue::new(&mut edited.group));

                        ui.label("Tint");
                        let mut rgba = [
                            edited.color.red,
                            edited.color.green,
                            edited.color.blue,
                            edited.color.alpha,
                        ];
                        let popup_id = ui.auto_id_with("popup");
                        let response = ui.color_edit_button_rgba_unmultiplied(&mut rgba);
                        let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
                        let popup_closed = editor.tint_popup_open && !popup_open;
                        editor.tint_popup_open = popup_open;
                        if response.changed() {
                            edited.color = LinearRgba::new(rgba[0], rgba[1], rgba[2], rgba[3]);
                            changed = true;
                        }
                        edit_started |= response.drag_started() || response.gained_focus();
                        edit_finished |=
                            response.drag_stopped() || response.lost_focus() || popup_closed;
                        ui.end_row();
                    });

                let had_session = editor.inspector_before.is_some();
                // A change without a fresh start event (such as a colour
                // popup or a field kept focused across undo) opens a session
                // lazily so the gesture still collapses to one undo entry.
                if changed && editor.inspector_before.is_none() {
                    editor.inspector_before = Some(elem.clone());
                }
                if changed {
                    edited.recompute_position(renderer);
                    edited.retint(lighting);
                    renderer.update_element(edited.clone());
                }
                // Close the session after applying this frame's change so a
                // release frame's final delta joins the same undo entry.
                if edit_finished {
                    editor.finish_inspector_edit(renderer);
                }
                // Moving focus between fields closes the old session above
                // and baselines this frame's settled state for the new field.
                if edit_started
                    && (!edit_finished || had_session)
                    && editor.inspector_before.is_none()
                {
                    editor.inspector_before = Some(if changed { edited } else { elem });
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Bring Front").clicked() {
                        actions.bring_front = true;
                    }
                    if ui.button("Send Back").clicked() {
                        actions.send_back = true;
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("Duplicate [Ctrl+D]").clicked() {
                        actions.duplicate = true;
                    }
                    if ui.button("Delete [Del]").clicked() {
                        actions.delete = true;
                    }
                });
            } else {
                editor.tint_popup_open = false;
                brush_panel_ui(ui, editor);
            }
        });
    actions
}

fn brush_panel_ui(ui: &mut egui::Ui, editor: &mut EditorState) {
    ui.heading("Brush");
    if let Some(def_id) = editor.brush.definition_id {
        ui.label(format!("Active Sprite: #{def_id}"));
    } else {
        ui.label("Select a sprite from the Palette");
    }

    ui.separator();
    let prev_snap = editor.brush.snap_to_surface;
    ui.checkbox(&mut editor.brush.snap_to_surface, "Snap Z to surface");
    if prev_snap != editor.brush.snap_to_surface {
        if editor.brush.snap_to_surface {
            editor.brush.target_z = 0;
        } else {
            editor.brush.target_z = editor.hovered_surface_z;
        }
    }

    egui::Grid::new("brush_grid")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label(if editor.brush.snap_to_surface {
                "Z Offset"
            } else {
                "Target Z"
            });
            ui.add(egui::DragValue::new(&mut editor.brush.target_z).speed(0.2));
            ui.end_row();

            ui.label("Height");
            ui.add(egui::DragValue::new(&mut editor.brush.height).speed(0.2));
            ui.end_row();

            ui.label("Alt Order");
            ui.add(egui::DragValue::new(&mut editor.brush.altitude_order).speed(0.2));
            ui.end_row();

            ui.label("Layer");
            ui.add(egui::DragValue::new(&mut editor.brush.layer).range(0..=127));
            ui.end_row();

            ui.label("Group");
            ui.add(egui::DragValue::new(&mut editor.brush.group));
            ui.end_row();

            ui.label("Tint");
            ui.color_edit_button_rgba_unmultiplied(&mut editor.brush.color);
            ui.end_row();
        });
}

#[derive(SystemParam)]
pub struct EditorInputParams<'w, 's> {
    time: Res<'w, Time>,
    images: Res<'w, Assets<Image>>,
    keys: Res<'w, ButtonInput<KeyCode>>,
    mouse_buttons: MessageReader<'w, 's, MouseButtonInput>,
    windows: Query<'w, 's, &'static Window>,
    cameras: Query<'w, 's, (&'static Camera, &'static GlobalTransform), With<MainCamera>>,
    camera_controller: Res<'w, CameraController>,
    egui_contexts: Query<'w, 's, &'static mut bevy_egui::EguiContext, With<PrimaryEguiContext>>,
    catalog: Res<'w, MapCatalog>,
    settings: Res<'w, MapViewSettings>,
    renderer: ResMut<'w, MapRenderer>,
    editor: ResMut<'w, EditorState>,
    sprites: Query<'w, 's, &'static mut Transform, (With<MapSprite>, Without<MainCamera>)>,
}

pub fn editor_input_system(params: EditorInputParams<'_, '_>) {
    let EditorInputParams {
        time,
        images,
        keys,
        mut mouse_buttons,
        windows,
        cameras,
        camera_controller,
        mut egui_contexts,
        catalog,
        settings,
        mut renderer,
        mut editor,
        mut sprites,
    } = params;
    let EguiInputState {
        cursor_pos,
        over_ui: is_over_egui,
        wants_keyboard,
    } = egui_input_state(&windows, &mut egui_contexts, camera_controller.canvas_rect);

    let elapsed = time.elapsed();

    // Update hovered world & isometric cell (only when pointer is on the map canvas)
    if !is_over_egui
        && let Some(cursor_pos) = cursor_pos
        && let Ok((camera, cam_transform)) = cameras.single()
        && let Ok(world_pos) = camera.viewport_to_world_2d(cam_transform, cursor_pos)
    {
        editor.hovered_world = Some(world_pos);
        if editor.brush.snap_to_surface
            && !editor.painting_active
            && let Some(surface) =
                renderer.pick_at_world(world_pos.x, world_pos.y, &settings, &images, elapsed)
        {
            editor.hovered_surface_z = surface.cell_z;
        }
        let eff_z = editor.effective_brush_z();
        editor.hovered_cell = Some(screen_to_iso(world_pos.x, world_pos.y, i32::from(eff_z)));
    } else {
        editor.hovered_world = None;
        editor.hovered_cell = None;
    }

    // Keyboard shortcuts
    let ctrl = keys.pressed(KeyCode::ControlLeft)
        || keys.pressed(KeyCode::ControlRight)
        || keys.pressed(KeyCode::SuperLeft)
        || keys.pressed(KeyCode::SuperRight);
    let shift = keys.pressed(KeyCode::ShiftLeft) || keys.pressed(KeyCode::ShiftRight);
    let alt = keys.pressed(KeyCode::AltLeft) || keys.pressed(KeyCode::AltRight);
    let space = keys.pressed(KeyCode::Space);

    if !wants_keyboard {
        if ctrl && keys.just_pressed(KeyCode::KeyZ) {
            if shift {
                editor.redo(&mut renderer);
            } else {
                editor.undo(&mut renderer);
            }
        } else if ctrl && keys.just_pressed(KeyCode::KeyY) {
            editor.redo(&mut renderer);
        } else if ctrl && keys.just_pressed(KeyCode::KeyD) {
            editor.duplicate_selected(&mut renderer, &settings.lighting);
        } else if !ctrl {
            if keys.just_pressed(KeyCode::KeyV) {
                editor.tool = EditorTool::Select;
            } else if keys.just_pressed(KeyCode::KeyB) {
                editor.tool = EditorTool::Place;
            } else if keys.just_pressed(KeyCode::KeyI) {
                editor.tool = EditorTool::Eyedropper;
            } else if keys.just_pressed(KeyCode::KeyE) {
                editor.tool = EditorTool::Erase;
            }

            let z_delta: i16 = if keys.just_pressed(KeyCode::BracketRight) {
                1
            } else if keys.just_pressed(KeyCode::BracketLeft) {
                -1
            } else {
                0
            };
            if z_delta != 0 {
                editor.nudge_z(&mut renderer, &settings.lighting, z_delta);
            }

            if keys.just_pressed(KeyCode::Delete) || keys.just_pressed(KeyCode::Backspace) {
                editor.delete_selected(&mut renderer);
            }
        }
    }

    // Mouse button handling
    for event in mouse_buttons.read() {
        if event.button != MouseButton::Left {
            continue;
        }
        match event.state {
            ButtonState::Pressed => {
                if is_over_egui || space {
                    continue;
                }
                let Some(world_pos) = editor.hovered_world else {
                    continue;
                };

                if alt || editor.tool == EditorTool::Eyedropper {
                    if let Some(picked) = renderer.pick_at_world(
                        world_pos.x,
                        world_pos.y,
                        &settings,
                        &images,
                        elapsed,
                    ) {
                        editor.apply_eyedropper(picked);
                    }
                    continue;
                }

                match editor.tool {
                    EditorTool::Select => {
                        if let Some(picked) = renderer
                            .pick_at_world(world_pos.x, world_pos.y, &settings, &images, elapsed)
                            .cloned()
                        {
                            editor.set_selected(Some(picked.uid), &renderer);
                            renderer.dragged_entity = picked.id;
                            let hover =
                                screen_to_iso(world_pos.x, world_pos.y, i32::from(picked.cell_z));
                            editor.drag_state = Some(DragState {
                                uid: picked.uid,
                                cell_offset: (picked.cell_x - hover.0, picked.cell_y - hover.1),
                                current_cell: (picked.cell_x, picked.cell_y),
                                before: picked,
                            });
                        } else {
                            editor.set_selected(None, &renderer);
                        }
                    }
                    EditorTool::Place => {
                        editor.painting_active = true;
                        editor.last_painted_cell = None;
                        if let Some(cell) = editor.hovered_cell {
                            PlacementContext {
                                editor: &mut editor,
                                renderer: &mut renderer,
                                catalog: &catalog,
                                settings: &settings,
                                images: &images,
                                elapsed,
                            }
                            .place_at_cell(cell, Some(world_pos));
                            editor.last_painted_cell = Some(cell);
                        }
                    }
                    EditorTool::Erase => {
                        editor.erasing_active = true;
                        if let Some(picked) = renderer
                            .pick_at_world(world_pos.x, world_pos.y, &settings, &images, elapsed)
                            .cloned()
                        {
                            editor.erase_element(&mut renderer, picked.uid);
                        }
                    }
                    EditorTool::Eyedropper => {}
                }
            }
            ButtonState::Released => {
                editor.commit_drag(&mut renderer, &settings.lighting);
                editor.painting_active = false;
                editor.last_painted_cell = None;
                editor.erasing_active = false;
            }
        }
    }

    // Continuous drag updates: move the live sprite immediately and only
    // commit the new cell to the R* tree when the drag is released.
    if !is_over_egui && !space {
        let hovered_world = editor.hovered_world;
        if let Some(drag) = &mut editor.drag_state
            && let Some(world_pos) = hovered_world
        {
            let hover = screen_to_iso(world_pos.x, world_pos.y, i32::from(drag.before.cell_z));
            let target_x = hover.0 + drag.cell_offset.0;
            let target_y = hover.1 + drag.cell_offset.1;
            if drag.current_cell != (target_x, target_y) {
                drag.current_cell = (target_x, target_y);
                if let Some(entity) = drag.before.id
                    && let Ok(mut transform) = sprites.get_mut(entity)
                {
                    let (x, y) = sprite_screen_position(
                        target_x,
                        target_y,
                        drag.before.cell_z,
                        drag.before.height,
                        drag.before.origin,
                    );
                    transform.translation.x = x;
                    transform.translation.y = y;
                }
            }
        } else if editor.painting_active
            && let Some(cell) = editor.hovered_cell
            && editor.last_painted_cell != Some(cell)
        {
            let wp = editor.hovered_world;
            PlacementContext {
                editor: &mut editor,
                renderer: &mut renderer,
                catalog: &catalog,
                settings: &settings,
                images: &images,
                elapsed,
            }
            .place_at_cell(cell, wp);
            editor.last_painted_cell = Some(cell);
        } else if editor.erasing_active
            && let Some(world_pos) = editor.hovered_world
            && let Some(picked) = renderer
                .pick_at_world(world_pos.x, world_pos.y, &settings, &images, elapsed)
                .cloned()
        {
            editor.erase_element(&mut renderer, picked.uid);
        }
    }
}

/// The editor state and read-only context needed to place elements.
struct PlacementContext<'a> {
    editor: &'a mut EditorState,
    renderer: &'a mut MapRenderer,
    catalog: &'a MapCatalog,
    settings: &'a MapViewSettings,
    images: &'a Assets<Image>,
    elapsed: Duration,
}

impl PlacementContext<'_> {
    fn place_at_cell(&mut self, (cell_x, cell_y): (i32, i32), world_pos: Option<Vec2>) {
        let Some(def_id) = self.editor.brush.definition_id else {
            return;
        };
        let Some(def) = self.catalog.sprites.get(def_id) else {
            return;
        };
        let eff_z = self.editor.effective_brush_z();
        let alt_order = self
            .editor
            .brush
            .altitude_order
            .max(self.renderer.next_altitude_order_at(cell_x, cell_y));

        let (cx, cy) = iso_to_screen(cell_x, cell_y, i32::from(eff_z));
        let mut surface_anchor: Option<u64> = self
            .renderer
            .pick_at_world(cx, cy, self.settings, self.images, self.elapsed)
            .map(|p| p.uid);
        if let Some(wp) = world_pos
            && let Some(picked) =
                self.renderer
                    .pick_at_world(wp.x, wp.y, self.settings, self.images, self.elapsed)
            && surface_anchor
                .and_then(|uid| self.renderer.get_element(uid))
                .is_none_or(|anchor| picked.position.z > anchor.position.z)
        {
            surface_anchor = Some(picked.uid);
        }

        let [r, g, b, a] = self.editor.brush.color;
        let mut elem = self.renderer.build_renderable(RenderableSpec {
            def,
            cell_x,
            cell_y,
            cell_z: eff_z,
            height: self.editor.brush.height,
            altitude_order: alt_order,
            group: self.editor.brush.group,
            layer: self.editor.brush.layer,
            color: LinearRgba::new(r, g, b, a),
            lighting: &self.settings.lighting,
        });
        if let Some(anchor_uid) = surface_anchor
            && let Some(min_front_z) = self
                .renderer
                .get_element(anchor_uid)
                .map(|anchor| anchor.position.z)
            && elem.position.z <= min_front_z
        {
            elem.position.z =
                self.renderer
                    .place_above(min_front_z, Some(anchor_uid), elem.envelope(), None);
        }
        self.editor.set_selected(Some(elem.uid), self.renderer);
        self.renderer.insert_element(elem.clone());
        self.editor.history.push(EditAction::Place(elem));
    }
}

#[derive(SystemParam)]
pub struct EditorGhostParams<'w, 's> {
    commands: Commands<'w, 's>,
    assets: Res<'w, AssetServer>,
    atlas_layouts: ResMut<'w, Assets<TextureAtlasLayout>>,
    catalog: Res<'w, MapCatalog>,
    windows: Query<'w, 's, &'static Window>,
    camera_controller: Res<'w, CameraController>,
    renderer: ResMut<'w, MapRenderer>,
    editor: ResMut<'w, EditorState>,
    egui_contexts: Query<'w, 's, &'static mut bevy_egui::EguiContext, With<PrimaryEguiContext>>,
    ghosts: Query<'w, 's, (&'static mut Sprite, &'static mut Transform)>,
}

pub fn editor_ghost_system(params: EditorGhostParams<'_, '_>) {
    let EditorGhostParams {
        mut commands,
        assets,
        mut atlas_layouts,
        catalog,
        windows,
        camera_controller,
        mut renderer,
        mut editor,
        mut egui_contexts,
        mut ghosts,
    } = params;
    let EguiInputState {
        over_ui: is_over_egui,
        ..
    } = egui_input_state(&windows, &mut egui_contexts, camera_controller.canvas_rect);

    let should_show = editor.tool == EditorTool::Place
        && !is_over_egui
        && editor.hovered_cell.is_some()
        && editor.brush.definition_id.is_some();

    if !should_show {
        if let Some(entity) = editor.ghost_entity.take()
            && commands.get_entity(entity).is_ok()
        {
            commands.entity(entity).despawn();
        }
        editor.ghost_def_id = None;
        return;
    }

    let Some(def_id) = editor.brush.definition_id else {
        return;
    };
    let Some(def) = catalog.sprites.get(def_id) else {
        return;
    };
    let Some((cell_x, cell_y)) = editor.hovered_cell else {
        return;
    };
    let eff_z = editor.effective_brush_z();
    let (x, y) = sprite_screen_position(cell_x, cell_y, eff_z, editor.brush.height, def.origin());
    let pos = Vec3::new(x, y, 900.0);
    let [r, g, b, a] = editor.brush.color;
    let ghost_color = premultiplied_tint(LinearRgba::new(r, g, b, a * 0.55));

    if editor.ghost_def_id != Some(def_id) {
        if let Some(old) = editor.ghost_entity.take()
            && commands.get_entity(old).is_ok()
        {
            commands.entity(old).despawn();
        }
        let (img, layout) = renderer.sprite_asset(def, &assets, &mut atlas_layouts);
        let (dw, dh) = def.texture_size();
        let mut sprite = Sprite::from_atlas_image(img, layout.into());
        sprite.color = ghost_color;
        sprite.flip_x = def.flags().is_flip();
        sprite.custom_size = Some(Vec2::new(f32::from(dw), f32::from(dh)));
        let entity = commands
            .spawn((
                sprite,
                Anchor::TOP_LEFT,
                Transform::from_translation(pos),
                RenderLayers::layer(OVERLAY_LAYER),
            ))
            .id();
        editor.ghost_entity = Some(entity);
        editor.ghost_def_id = Some(def_id);
    } else if let Some(entity) = editor.ghost_entity
        && let Ok((mut sprite, mut transform)) = ghosts.get_mut(entity)
    {
        if sprite.color != ghost_color {
            sprite.color = ghost_color;
        }
        if transform.translation != pos {
            transform.translation = pos;
        }
    }
}

#[derive(Component)]
pub struct EditorOverlayLine;

struct LineSpec {
    a: Vec2,
    b: Vec2,
    thickness: f32,
    z: f32,
    color: Color,
}

pub fn editor_overlay_system(
    mut commands: Commands<'_, '_>,
    mut pool: Query<
        '_,
        '_,
        (&mut Sprite, &mut Transform, &mut Visibility),
        With<EditorOverlayLine>,
    >,
    editor: Res<'_, EditorState>,
    renderer: Res<'_, MapRenderer>,
    cameras: Query<'_, '_, &Transform, (With<MainCamera>, Without<EditorOverlayLine>)>,
) {
    let zoom = cameras.single().map(|t| t.scale.x).unwrap_or(1.0);
    let thickness = (1.5 * zoom).max(1.0);
    let mut lines = Vec::with_capacity(48);
    let eff_z = i32::from(editor.effective_brush_z());

    // Subtle world-anchored isometric grid when dragging an element
    if editor.show_grid
        && let Some(drag) = &editor.drag_state
    {
        let z = i32::from(drag.before.cell_z);
        let center_cell = cameras
            .single()
            .map(|t| screen_to_iso(t.translation.x, t.translation.y, z))
            .unwrap_or((0, 0));
        let radius: i32 = (14.0 * zoom).clamp(10.0, 26.0) as i32;
        let grid_color = Color::srgba(1.0, 1.0, 1.0, 0.03);
        let (cx0, cy0) = iso_to_screen(0, 0, 0);
        let (cx1, cy1) = iso_to_screen(1, 0, 0);
        let dx_off_x = (cx1 - cx0) * 0.5;
        let dy_off_x = (cy1 - cy0) * 0.5;

        for offset in -radius..=radius + 1 {
            let x = center_cell.0 + offset;
            let (ax, ay) = iso_to_screen(x, center_cell.1 - radius, z);
            let (bx, by) = iso_to_screen(x, center_cell.1 + radius + 1, z);
            lines.push(LineSpec {
                a: Vec2::new(ax - dx_off_x, ay - dy_off_x),
                b: Vec2::new(bx - dx_off_x, by - dy_off_x),
                thickness: thickness * 0.75,
                z: 890.0,
                color: grid_color,
            });
        }

        let (cy_x1, cy_y1) = iso_to_screen(0, 1, 0);
        let dx_off_y = (cy_x1 - cx0) * 0.5;
        let dy_off_y = (cy_y1 - cy0) * 0.5;

        for offset in -radius..=radius + 1 {
            let y = center_cell.1 + offset;
            let (ax, ay) = iso_to_screen(center_cell.0 - radius, y, z);
            let (bx, by) = iso_to_screen(center_cell.0 + radius + 1, y, z);
            lines.push(LineSpec {
                a: Vec2::new(ax - dx_off_y, ay - dy_off_y),
                b: Vec2::new(bx - dx_off_y, by - dy_off_y),
                thickness: thickness * 0.75,
                z: 890.0,
                color: grid_color,
            });
        }
    }

    // Hovered isometric cell cursor
    if let Some((cx, cy)) = editor.hovered_cell {
        let d = iso_cell_diamond(cx, cy, eff_z);
        let cursor_color = match editor.tool {
            EditorTool::Select => Color::srgba(0.4, 0.85, 1.0, 0.9),
            EditorTool::Place => Color::srgba(0.35, 1.0, 0.55, 0.95),
            EditorTool::Eyedropper => Color::srgba(1.0, 0.85, 0.3, 0.95),
            EditorTool::Erase => Color::srgba(1.0, 0.35, 0.35, 0.95),
        };
        push_diamond(&mut lines, d, thickness * 1.4, 910.0, cursor_color);
    }

    // Selected element bounding box & base cell diamond
    if let Some(uid) = editor.selected_uid
        && let Some(elem) = renderer.get_element(uid)
    {
        // During a drag the R* tree still holds the pre-drag position; follow
        // the preview cell so the outline moves with the sprite.
        let dragging = editor
            .drag_state
            .as_ref()
            .filter(|drag| drag.uid == elem.uid);
        let (cell_x, cell_y) = dragging
            .map(|drag| drag.current_cell)
            .unwrap_or((elem.cell_x, elem.cell_y));
        let (x, y) = if dragging.is_some() {
            sprite_screen_position(cell_x, cell_y, elem.cell_z, elem.height, elem.origin)
        } else {
            (elem.position.x, elem.position.y)
        };
        let w = elem.render_size.x as f32;
        let h = elem.render_size.y as f32;
        let highlight = Color::srgba(1.0, 0.85, 0.2, 0.95);
        let box_pts = [
            Vec2::new(x, y),
            Vec2::new(x + w, y),
            Vec2::new(x + w, y - h),
            Vec2::new(x, y - h),
        ];
        for i in 0..4 {
            lines.push(LineSpec {
                a: box_pts[i],
                b: box_pts[(i + 1) % 4],
                thickness: thickness * 1.5,
                z: 920.0,
                color: highlight,
            });
        }

        let base_diamond = iso_cell_diamond(cell_x, cell_y, i32::from(elem.cell_z));
        push_diamond(
            &mut lines,
            base_diamond,
            thickness * 1.3,
            915.0,
            Color::srgba(1.0, 0.6, 0.2, 0.85),
        );
    }

    // Sync pooled line entities without despawning/respawning each frame
    let mut line_iter = lines.into_iter().filter_map(line_geometry);
    for (mut sprite, mut transform, mut vis) in &mut pool {
        if let Some((size, target_transform, color)) = line_iter.next() {
            if sprite.color != color {
                sprite.color = color;
            }
            if sprite.custom_size != Some(size) {
                sprite.custom_size = Some(size);
            }
            transform.set_if_neq(target_transform);
            vis.set_if_neq(Visibility::Inherited);
        } else {
            vis.set_if_neq(Visibility::Hidden);
        }
    }

    for (size, target_transform, color) in line_iter {
        commands.spawn((
            EditorOverlayLine,
            Sprite {
                color,
                custom_size: Some(size),
                ..default()
            },
            target_transform,
            RenderLayers::layer(OVERLAY_LAYER),
        ));
    }
}

fn push_diamond(
    lines: &mut Vec<LineSpec>,
    corners: [(f32, f32); 4],
    thickness: f32,
    z: f32,
    color: Color,
) {
    let pts = corners.map(|(x, y)| Vec2::new(x, y));
    for i in 0..4 {
        lines.push(LineSpec {
            a: pts[i],
            b: pts[(i + 1) % 4],
            thickness,
            z,
            color,
        });
    }
}

fn line_geometry(spec: LineSpec) -> Option<(Vec2, Transform, Color)> {
    let diff = spec.b - spec.a;
    let len = diff.length();
    if len <= 0.001 {
        return None;
    }
    let mid = (spec.a + spec.b) * 0.5;
    let angle = diff.y.atan2(diff.x);
    let mut transform = Transform::from_xyz(mid.x, mid.y, spec.z);
    transform.rotation = Quat::from_rotation_z(angle);
    Some((Vec2::new(len, spec.thickness), transform, spec.color))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::iso_to_screen;
    use crate::test_support::{test_renderable, test_renderer};

    #[test]
    fn screen_to_iso_roundtrips_iso_to_screen() {
        for (x, y, z) in [(0, 0, 0), (5, -3, 2), (-12, 18, -4), (42, 42, 0)] {
            let (wx, wy) = iso_to_screen(x, y, z);
            assert_eq!(screen_to_iso(wx, wy, z), (x, y));
        }
    }

    #[test]
    fn update_and_undo_preserve_entity_and_restore_state() {
        let mut world = World::new();
        let spawned_entity = world.spawn_empty().id();

        let mut renderer = test_renderer(Vec::new());
        let mut history = EditorHistory::default();

        let mut initial = test_renderable(renderer.allocate_uid(), 0.5, 0);
        initial.definition_id = 10;
        initial.cell_x = 1;
        initial.cell_y = 2;
        initial.texture_size = UVec2::new(32, 32);
        initial.render_size = UVec2::new(32, 32);
        renderer.insert_element(initial.clone());

        // Simulate rendering_system attaching a live Entity to the Renderable
        renderer.attach_entity_for_test(initial.uid, spawned_entity);
        let with_entity = renderer.get_element(initial.uid).unwrap().clone();
        initial.id = Some(spawned_entity);

        // Edit element coordinates and verify the attached Entity is preserved (not despawned)
        let mut moved = with_entity.clone();
        moved.cell_x = 5;
        moved.recompute_position(&mut renderer);
        renderer.update_element(moved.clone());
        history.push(EditAction::Replace {
            before: initial,
            after: moved,
        });

        let updated = renderer.get_element(with_entity.uid).unwrap();
        assert_eq!(updated.cell_x, 5);
        assert_eq!(updated.id, Some(spawned_entity));

        // Undo restores cell_x while keeping the same Entity
        assert_eq!(history.undo(&mut renderer), Some(with_entity.uid));
        assert_eq!(renderer.get_element(with_entity.uid).unwrap().cell_x, 1);
        assert_eq!(
            renderer.get_element(with_entity.uid).unwrap().id,
            Some(spawned_entity)
        );
    }

    #[test]
    fn inspector_edit_session_records_a_single_replacement() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();

        let mut edited = renderer.get_element(1).unwrap().clone();
        edited.cell_x = 5;
        edited.recompute_position(&mut renderer);
        renderer.update_element(edited);
        editor.finish_inspector_edit(&renderer);

        assert_eq!(editor.history.undo_len(), 1);
        assert_eq!(editor.history.undo(&mut renderer), Some(1));
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 0);
        assert_eq!(editor.history.redo(&mut renderer), Some(1));
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 5);
    }

    #[test]
    fn inspector_no_op_session_records_nothing() {
        let renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();
        editor.finish_inspector_edit(&renderer);

        assert_eq!(editor.history.undo_len(), 0);
        assert_eq!(editor.history.redo_len(), 0);
    }

    #[test]
    fn changing_selection_commits_the_pending_inspector_edit() {
        let mut renderer =
            test_renderer(vec![test_renderable(1, 5.0, 0), test_renderable(2, 6.0, 1)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();

        let mut edited = renderer.get_element(1).unwrap().clone();
        edited.cell_x = 5;
        edited.recompute_position(&mut renderer);
        renderer.update_element(edited);

        editor.set_selected(Some(2), &renderer);
        assert!(editor.inspector_before.is_none());
        assert_eq!(editor.selected_uid, Some(2));
        assert_eq!(editor.history.undo_len(), 1);

        editor.undo(&mut renderer);
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 0);
    }

    #[test]
    fn selecting_the_same_element_commits_pending_inspector_edit_before_drag() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let lighting = LightingState::default();
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();
        editor.tint_popup_open = true;

        let tint = LinearRgba::new(0.5, 0.25, 0.75, 1.0);
        let mut tinted = renderer.get_element(1).unwrap().clone();
        tinted.color = tint;
        tinted.retint(&lighting);
        renderer.update_element(tinted.clone());

        editor.set_selected(Some(1), &renderer);
        assert!(editor.inspector_before.is_none());
        assert!(!editor.tint_popup_open);
        assert_eq!(editor.history.undo_len(), 1);

        editor.drag_state = Some(DragState {
            uid: 1,
            before: tinted,
            cell_offset: (0, 0),
            current_cell: (3, 4),
        });
        editor.commit_drag(&mut renderer, &lighting);
        assert_eq!(editor.history.undo_len(), 2);

        editor.undo(&mut renderer);
        let after_drag_undo = renderer.get_element(1).unwrap();
        assert_eq!((after_drag_undo.cell_x, after_drag_undo.cell_y), (0, 0));
        assert_eq!(after_drag_undo.color, tint);

        editor.undo(&mut renderer);
        assert_eq!(renderer.get_element(1).unwrap().color, LinearRgba::WHITE);
    }

    #[test]
    fn history_push_clears_the_redo_stack() {
        let mut renderer = test_renderer(Vec::new());
        let mut history = EditorHistory::default();
        let first = test_renderable(renderer.allocate_uid(), 5.0, 0);
        renderer.insert_element(first.clone());
        history.push(EditAction::Place(first));

        assert_eq!(history.undo(&mut renderer), None);
        assert!(history.can_redo());
        history.push(EditAction::Place(test_renderable(2, 6.0, 1)));
        assert!(!history.can_redo());
        assert_eq!(history.undo_len(), 1);
    }

    #[test]
    fn history_undo_redo_roundtrips_place_remove_and_replace() {
        let mut renderer = test_renderer(Vec::new());
        let mut history = EditorHistory::default();

        let placed = test_renderable(renderer.allocate_uid(), 5.0, 0);
        renderer.insert_element(placed.clone());
        history.push(EditAction::Place(placed.clone()));
        assert_eq!(history.undo(&mut renderer), None);
        assert!(renderer.get_element(placed.uid).is_none());
        assert_eq!(history.redo(&mut renderer), Some(placed.uid));
        assert!(renderer.get_element(placed.uid).is_some());

        let before = renderer.get_element(placed.uid).unwrap().clone();
        let mut after = before.clone();
        after.cell_x = 4;
        after.recompute_position(&mut renderer);
        renderer.update_element(after.clone());
        history.push(EditAction::Replace { before, after });
        assert_eq!(history.undo(&mut renderer), Some(placed.uid));
        assert_eq!(renderer.get_element(placed.uid).unwrap().cell_x, 0);
        assert_eq!(history.redo(&mut renderer), Some(placed.uid));
        assert_eq!(renderer.get_element(placed.uid).unwrap().cell_x, 4);

        let removed = renderer.get_element(placed.uid).unwrap().clone();
        renderer.remove_element(placed.uid);
        history.push(EditAction::Remove(removed));
        assert_eq!(history.undo(&mut renderer), Some(placed.uid));
        assert!(renderer.get_element(placed.uid).is_some());
        assert_eq!(history.redo(&mut renderer), None);
        assert!(renderer.get_element(placed.uid).is_none());
    }

    #[test]
    fn no_op_undo_and_redo_preserve_selection() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);

        editor.undo(&mut renderer);
        assert_eq!(editor.selected_uid, Some(1));
        editor.redo(&mut renderer);
        assert_eq!(editor.selected_uid, Some(1));
    }

    #[test]
    fn redo_commits_pending_inspector_edit_without_clearing_selection() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();

        let mut edited = renderer.get_element(1).unwrap().clone();
        edited.cell_x = 5;
        edited.recompute_position(&mut renderer);
        renderer.update_element(edited);

        editor.redo(&mut renderer);
        assert_eq!(editor.selected_uid, Some(1));
        assert_eq!(editor.history.undo_len(), 1);
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 5);
    }

    #[test]
    fn effective_brush_z_respects_snap_and_saturates() {
        let mut editor = EditorState {
            hovered_surface_z: 120,
            brush: BrushSettings {
                target_z: -5,
                ..BrushSettings::default()
            },
            ..EditorState::default()
        };
        assert_eq!(editor.effective_brush_z(), 115);
        editor.brush.target_z = i16::MAX;
        assert_eq!(editor.effective_brush_z(), i16::MAX);

        editor.brush.snap_to_surface = false;
        editor.brush.target_z = -42;
        assert_eq!(editor.effective_brush_z(), -42);
    }

    #[test]
    fn apply_eyedropper_copies_brush_and_switches_tool() {
        let mut editor = EditorState::default();
        let mut picked = test_renderable(1, 5.0, 0);
        picked.definition_id = 42;
        picked.cell_z = 7;
        picked.height = 3;
        picked.altitude_order = 2;
        picked.layer = 4;
        picked.group = 9;
        picked.color = LinearRgba::new(0.25, 0.5, 0.75, 0.8);

        editor.apply_eyedropper(&picked);
        assert_eq!(editor.tool, EditorTool::Place);
        assert_eq!(editor.brush.definition_id, Some(42));
        assert_eq!(editor.hovered_surface_z, 7);
        assert_eq!(editor.brush.target_z, 0);
        assert_eq!(editor.brush.height, 3);
        assert_eq!(editor.brush.altitude_order, 2);
        assert_eq!(editor.brush.layer, 4);
        assert_eq!(editor.brush.group, 9);
        assert_eq!(editor.brush.color, [0.25, 0.5, 0.75, 0.8]);

        editor.brush.snap_to_surface = false;
        picked.cell_z = -4;
        editor.apply_eyedropper(&picked);
        assert_eq!(editor.brush.target_z, -4);
    }

    #[test]
    fn duplicate_selected_offsets_and_records_placement() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        let before = renderer.get_element(1).unwrap().clone();
        editor.drag_state = Some(DragState {
            uid: 1,
            before,
            cell_offset: (0, 0),
            current_cell: (2, 3),
        });
        renderer.dragged_entity = Some(World::new().spawn_empty().id());

        editor.duplicate_selected(&mut renderer, &LightingState::default());
        assert_eq!(editor.selected_uid, Some(2));
        assert!(editor.drag_state.is_none());
        assert!(renderer.dragged_entity.is_none());
        let dup = renderer.get_element(2).unwrap();
        assert_eq!(dup.cell_x, 1);
        assert_eq!(dup.definition_id, 1);
        assert_eq!(editor.history.undo_len(), 1);

        editor.undo(&mut renderer);
        assert!(renderer.get_element(2).is_none());
    }

    #[test]
    fn delete_selected_removes_element_and_cancels_drag() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let before = renderer.get_element(1).unwrap().clone();
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.drag_state = Some(DragState {
            uid: 1,
            before,
            cell_offset: (0, 0),
            current_cell: (2, 3),
        });
        let entity = World::new().spawn_empty().id();
        renderer.dragged_entity = Some(entity);

        editor.delete_selected(&mut renderer);
        assert_eq!(editor.selected_uid, None);
        assert!(editor.drag_state.is_none());
        assert!(renderer.dragged_entity.is_none());
        assert!(renderer.get_element(1).is_none());
        assert_eq!(editor.history.undo_len(), 1);

        editor.undo(&mut renderer);
        assert!(renderer.get_element(1).is_some());
        assert_eq!(editor.selected_uid, Some(1));
    }

    #[test]
    fn delete_selected_commits_pending_inspector_edit_before_removing() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();

        let mut edited = renderer.get_element(1).unwrap().clone();
        edited.cell_x = 5;
        edited.recompute_position(&mut renderer);
        renderer.update_element(edited);

        editor.delete_selected(&mut renderer);
        assert_eq!(editor.history.undo_len(), 2);
        assert!(renderer.get_element(1).is_none());

        editor.undo(&mut renderer);
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 5);
        editor.undo(&mut renderer);
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 0);
    }

    #[test]
    fn erase_element_commits_pending_inspector_edit_before_removing_other_element() {
        let mut renderer =
            test_renderer(vec![test_renderable(1, 5.0, 0), test_renderable(2, 6.0, 1)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();

        let mut edited = renderer.get_element(1).unwrap().clone();
        edited.cell_x = 5;
        edited.recompute_position(&mut renderer);
        renderer.update_element(edited);

        editor.erase_element(&mut renderer, 2);
        assert!(renderer.get_element(2).is_none());
        assert_eq!(editor.selected_uid, Some(1));
        assert_eq!(editor.history.undo_len(), 2);

        editor.undo(&mut renderer);
        assert!(renderer.get_element(2).is_some());
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 5);

        editor.undo(&mut renderer);
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 0);
    }

    #[test]
    fn nudge_z_updates_selection_or_brush() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        let lighting = LightingState::default();
        editor.tool = EditorTool::Select;
        editor.set_selected(Some(1), &renderer);

        editor.nudge_z(&mut renderer, &lighting, 2);
        assert_eq!(renderer.get_element(1).unwrap().cell_z, 2);
        assert_eq!(editor.history.undo_len(), 1);

        editor.tool = EditorTool::Place;
        editor.brush.target_z = 10;
        editor.nudge_z(&mut renderer, &lighting, -3);
        assert_eq!(editor.brush.target_z, 7);
        assert_eq!(renderer.get_element(1).unwrap().cell_z, 2);
    }

    #[test]
    fn commit_drag_commits_moved_cell_once() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let lighting = LightingState::default();
        let mut editor = EditorState::default();

        let before = renderer.get_element(1).unwrap().clone();
        editor.drag_state = Some(DragState {
            uid: 1,
            before,
            cell_offset: (0, 0),
            current_cell: (3, 4),
        });
        editor.commit_drag(&mut renderer, &lighting);
        assert_eq!(renderer.get_element(1).unwrap().cell_x, 3);
        assert_eq!(renderer.get_element(1).unwrap().cell_y, 4);
        assert_eq!(editor.history.undo_len(), 1);
        assert!(renderer.dragged_entity.is_none());

        // Releasing without moving the cell records no duplicate action.
        let before = renderer.get_element(1).unwrap().clone();
        editor.drag_state = Some(DragState {
            uid: 1,
            before,
            cell_offset: (0, 0),
            current_cell: (3, 4),
        });
        editor.commit_drag(&mut renderer, &lighting);
        assert_eq!(editor.history.undo_len(), 1);
    }

    #[test]
    fn commit_drag_commits_pending_inspector_edit_before_moving() {
        let mut renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let lighting = LightingState::default();
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor.inspector_before = renderer.get_element(1).cloned();
        editor.drag_state = Some(DragState {
            uid: 1,
            before: renderer.get_element(1).unwrap().clone(),
            cell_offset: (0, 0),
            current_cell: (3, 4),
        });

        let tint = LinearRgba::new(0.5, 0.25, 0.75, 1.0);
        let mut tinted = renderer.get_element(1).unwrap().clone();
        tinted.color = tint;
        tinted.retint(&lighting);
        renderer.update_element(tinted);

        editor.commit_drag(&mut renderer, &lighting);
        assert_eq!(editor.history.undo_len(), 2);

        editor.undo(&mut renderer);
        let after_drag_undo = renderer.get_element(1).unwrap();
        assert_eq!((after_drag_undo.cell_x, after_drag_undo.cell_y), (0, 0));
        assert_eq!(after_drag_undo.color, tint);

        editor.undo(&mut renderer);
        assert_eq!(renderer.get_element(1).unwrap().color, LinearRgba::WHITE);
    }

    #[test]
    fn reset_for_map_clears_transient_state_and_history() {
        let renderer = test_renderer(vec![test_renderable(1, 5.0, 0)]);
        let mut editor = EditorState::default();
        editor.set_selected(Some(1), &renderer);
        editor
            .history
            .push(EditAction::Place(test_renderable(99, 0.0, 0)));
        editor.painting_active = true;
        editor.erasing_active = true;
        editor.last_painted_cell = Some((1, 2));
        editor.inspector_before = renderer.get_element(1).cloned();
        editor.tint_popup_open = true;
        editor.brush.snap_to_surface = false;
        editor.brush.target_z = 9;
        editor.brush.definition_id = None;

        editor.reset_for_map(42, &renderer);
        assert_eq!(editor.last_map_id, Some(42));
        assert_eq!(editor.selected_uid, None);
        assert!(editor.drag_state.is_none());
        assert!(!editor.painting_active);
        assert!(!editor.erasing_active);
        assert_eq!(editor.last_painted_cell, None);
        assert_eq!(editor.history.undo_len(), 0);
        assert!(editor.inspector_before.is_none());
        assert!(!editor.tint_popup_open);
        assert_eq!(editor.brush.definition_id, Some(1));
        assert_eq!(editor.brush.target_z, renderer.default_ground_z());
        assert!(editor.egui_textures.is_empty());
    }

    #[test]
    fn line_geometry_computes_midpoint_length_and_angle() {
        let color = Color::WHITE;
        let spec = LineSpec {
            a: Vec2::new(0.0, 0.0),
            b: Vec2::new(3.0, 4.0),
            thickness: 2.0,
            z: 7.0,
            color,
        };
        let (size, transform, out_color) = line_geometry(spec).unwrap();
        assert_eq!(size, Vec2::new(5.0, 2.0));
        assert_eq!(transform.translation, Vec3::new(1.5, 2.0, 7.0));
        assert_eq!(out_color, color);
        let expected = Quat::from_rotation_z(4.0_f32.atan2(3.0));
        assert!(transform.rotation.dot(expected).abs() > 0.999_999);

        let degenerate = LineSpec {
            a: Vec2::ZERO,
            b: Vec2::new(0.0005, 0.0),
            thickness: 1.0,
            z: 0.0,
            color,
        };
        assert!(line_geometry(degenerate).is_none());
    }
}
