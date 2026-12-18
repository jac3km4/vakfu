//! Shared fixtures and temporary-file helpers for unit tests.

use std::io::Write;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bevy::prelude::*;

use crate::assets::LightDef;
use crate::render::{MapRenderer, Renderable};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// A uniquely named temporary file or directory removed on drop.
#[derive(Debug)]
pub(crate) struct TempPath {
    path: PathBuf,
    is_dir: bool,
}

impl TempPath {
    fn unique(prefix: &str, extension: &str) -> PathBuf {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let extension = if extension.is_empty() {
            String::new()
        } else {
            format!(".{extension}")
        };
        std::env::temp_dir().join(format!(
            "vakfu-{prefix}-{}-{id}{extension}",
            std::process::id()
        ))
    }

    /// Reserves a temporary file path. The file is not created.
    pub(crate) fn file(prefix: &str, extension: &str) -> Self {
        Self {
            path: Self::unique(prefix, extension),
            is_dir: false,
        }
    }

    /// Creates a temporary directory.
    pub(crate) fn dir(prefix: &str) -> Self {
        let path = Self::unique(prefix, "");
        std::fs::create_dir_all(&path).unwrap();
        Self { path, is_dir: true }
    }
}

impl Deref for TempPath {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for TempPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.is_dir {
            drop(std::fs::remove_dir_all(&self.path));
        } else {
            drop(std::fs::remove_file(&self.path));
        }
    }
}

/// Writes a stored (uncompressed) zip archive with the given entries.
pub(crate) fn write_jar(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
}

/// Builds a minimal `Renderable` suitable for renderer unit tests.
pub(crate) fn test_renderable(uid: u64, z: f32, hashcode: i64) -> Renderable {
    Renderable {
        uid,
        definition_id: 1,
        position: Vec3::new(0.0, 0.0, z),
        origin: (0, 0),
        cell_x: 0,
        cell_y: 0,
        cell_z: 0,
        height: 0,
        altitude_order: 0,
        before_mobile: false,
        hashcode,
        texture_size: UVec2::splat(10),
        render_size: UVec2::splat(10),
        color: LinearRgba::WHITE,
        color_tinted: LinearRgba::WHITE,
        light: LightDef::DEFAULT,
        texture_id: 1,
        flip_x: false,
        animation: crate::assets::Animation::None,
        group: 0,
        layer: 0,
        visibility_mask: 0,
        group_alpha: 1.0,
        id: None,
    }
}

/// Builds a `MapRenderer` containing `elements`.
pub(crate) fn test_renderer(elements: Vec<Renderable>) -> MapRenderer {
    MapRenderer::from_test_elements(elements)
}
