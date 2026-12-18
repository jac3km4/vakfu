mod day_light;
mod groups;
mod light;
mod map;
mod sprite;
mod tgam;

use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bevy::asset::io::{AssetReaderError, ErasedAssetReader, VecReader};
use bevy::asset::{AssetLoader, RenderAssetUsages};
use bevy::ecs::resource::Resource;
use bevy::image::Image;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use byte::TryRead;
use byte::ctx::LittleEndian;
pub use day_light::{DayLightError, DayLightTable};
pub use groups::GroupVisibility;
use hashbrown::HashMap;
pub use light::{LightDef, LightMap, LightingState, PointLight2d};
pub use map::{
    Map, MapChunk, MapElementDetails, Rgba, TINT_SCALE, element_hashcode, iso_cell_diamond,
    iso_to_screen, screen_to_iso, sorted_altitude_order, sprite_screen_position,
};
pub use sprite::{Animation, Frames, MapSpriteDefinition, MapSpriteLibrary};
pub use tgam::{Tgam, TgamMask, round_up_to_power_of_two};
use thiserror::Error;

/// Returns whether a zip entry name refers to a map or light chunk.
///
/// Chunk entries are named after their cell coordinates, e.g. `12-34_`;
/// trimming the numeric coordinates leaves the trailing underscore.
pub(crate) fn is_chunk_entry_name(name: &str) -> bool {
    name.trim_matches(|c: char| c.is_numeric() || c == '-') == "_"
}

/// Upper bound on capacity reserved up front from a zip header's claimed size.
const MAX_ENTRY_PREALLOC: usize = 8 * 1024 * 1024;

/// Caps header-driven preallocation; `read_to_end` grows larger entries as needed.
fn entry_prealloc(size: u64) -> usize {
    usize::try_from(size)
        .unwrap_or(usize::MAX)
        .min(MAX_ENTRY_PREALLOC)
}

/// Calls `f` with the bytes of every chunk entry in `archive`.
///
/// A single buffer is reused across entries to avoid a fresh allocation per
/// chunk.
pub(crate) fn for_each_chunk_entry<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    mut f: impl FnMut(&[u8]) -> Result<(), AssetError>,
) -> Result<(), AssetError> {
    let mut buffer = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name()?;
        if !is_chunk_entry_name(&name) {
            continue;
        }
        let capacity = entry_prealloc(entry.size());
        buffer.clear();
        buffer.reserve(capacity);
        entry.read_to_end(&mut buffer)?;
        f(&buffer)?;
    }
    Ok(())
}

#[derive(Debug, Clone, bevy::reflect::TypePath)]
pub struct TgamLoader {
    masks: TgamMaskLibrary,
}

impl TgamLoader {
    /// Creates a loader that records each texture's packed alpha mask.
    pub fn new(masks: TgamMaskLibrary) -> Self {
        Self { masks }
    }
}

/// Packed TGAM alpha masks, keyed by texture id.
///
/// The loader populates this while decoding textures; picking consults it to
/// mirror `DisplayedScreenElement.fineHitTest`.
#[derive(Debug, Clone, Default, Resource)]
pub struct TgamMaskLibrary(Arc<Mutex<HashMap<i32, Arc<TgamMask>>>>);

impl TgamMaskLibrary {
    /// Records a texture's mask.
    pub fn insert(&self, texture_id: i32, mask: TgamMask) {
        if let Ok(mut masks) = self.0.lock() {
            masks.insert(texture_id, Arc::new(mask));
        }
    }

    /// Returns the mask for `texture_id`, if the texture declared one.
    pub fn get(&self, texture_id: i32) -> Option<Arc<TgamMask>> {
        self.0
            .lock()
            .ok()
            .and_then(|masks| masks.get(&texture_id).cloned())
    }
}

impl AssetLoader for TgamLoader {
    type Asset = Image;
    type Error = AssetError;
    type Settings = ();

    async fn load(
        &self,
        reader: &mut dyn bevy::asset::io::Reader,
        _settings: &Self::Settings,
        load_context: &mut bevy::asset::LoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await?;

        let (tgam, _) = Tgam::try_read(&bytes, LittleEndian)?;
        if let Some(mask) = TgamMask::from_tgam(&tgam)
            && let Some(texture_id) = texture_id_from_path(load_context.path())
        {
            self.masks.insert(texture_id, mask);
        }
        let extent = Extent3d {
            width: tgam.padded_width(),
            height: tgam.padded_height(),
            depth_or_array_layers: 1,
        };
        let img = Image::new(
            extent,
            TextureDimension::D2,
            tgam.rgba().to_vec(),
            TextureFormat::Rgba8Unorm,
            RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
        );
        Ok(img)
    }

    fn extensions(&self) -> &[&str] {
        &["tgam"]
    }
}

/// Extracts the numeric texture id from a `gfx/{id}.tgam` asset path.
fn texture_id_from_path(path: &bevy::asset::AssetPath<'_>) -> Option<i32> {
    path.path()
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.parse::<i32>().ok())
}

#[derive(Debug, Clone)]
pub struct JarAssetSource {
    path: Arc<PathBuf>,
    /// Idle [`ZipArchive`] handles, each with its own open file and parsed
    /// central directory. Bevy decompresses assets on the async task pool;
    /// a single shared archive behind a mutex serialised every read. Handles
    /// are only borrowed from this pool for the duration of a read.
    idle: Arc<Mutex<Vec<zip::ZipArchive<BufReader<File>>>>>,
}

/// Upper bound on pooled archive handles. A burst of concurrent loads should
/// keep reusing its peak handles, but the pool must not retain that peak (and
/// one file descriptor plus central directory each) forever.
const MAX_IDLE_ARCHIVES: usize = 8;

impl JarAssetSource {
    pub fn new(path: impl AsRef<Path>) -> Result<Self, AssetError> {
        let path = path.as_ref();
        // Validate the archive eagerly so startup fails with a clear error.
        open_archive(path)?;
        Ok(Self {
            path: Arc::new(path.to_path_buf()),
            idle: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Takes an idle archive handle, opening a new one when the pool is empty.
    fn acquire(&self) -> Result<zip::ZipArchive<BufReader<File>>, AssetReaderError> {
        let pooled = self.idle.lock().map_err(lock_poisoned)?.pop();
        match pooled {
            Some(archive) => Ok(archive),
            None => open_archive_reader(&self.path),
        }
    }

    /// Returns a handle to the pool once a read has finished.
    fn release(&self, archive: zip::ZipArchive<BufReader<File>>) {
        if let Ok(mut idle) = self.idle.lock()
            && idle.len() < MAX_IDLE_ARCHIVES
        {
            idle.push(archive);
        }
    }
}

/// Opens the archive, formatting I/O failures with the archive path.
pub(crate) fn open_archive(path: &Path) -> Result<zip::ZipArchive<BufReader<File>>, AssetError> {
    let file = File::open(path).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("failed to open archive '{}': {err}", path.display()),
        )
    })?;
    zip::ZipArchive::new(BufReader::new(file))
        .map_err(|err| match err {
            zip::result::ZipError::Io(io_err) => zip::result::ZipError::Io(std::io::Error::new(
                io_err.kind(),
                format!("failed to read archive '{}': {io_err}", path.display()),
            )),
            other => other,
        })
        .map_err(AssetError::from)
}

/// Reads `name` from an already-open archive into memory.
///
/// Returns `Ok(None)` when the archive has no such entry, letting callers treat
/// optional sidecar files such as `groups.lib` as absent rather than invalid.
pub(crate) fn read_archive_entry<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<Option<Vec<u8>>, AssetError> {
    let mut entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::with_capacity(entry_prealloc(entry.size()));
    entry.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Opens the archive for a read, formatting I/O failures with the archive path.
fn open_archive_reader(path: &Path) -> Result<zip::ZipArchive<BufReader<File>>, AssetReaderError> {
    open_archive(path).map_err(|err| {
        let kind = match &err {
            AssetError::Io(io) | AssetError::Zip(zip::result::ZipError::Io(io)) => io.kind(),
            _ => std::io::ErrorKind::Other,
        };
        AssetReaderError::Io(std::io::Error::new(kind, err).into())
    })
}

fn lock_poisoned<T>(_: T) -> AssetReaderError {
    AssetReaderError::Io(std::io::Error::other("asset archive lock poisoned").into())
}

/// Reads a single archive entry into memory.
fn read_entry(
    archive: &mut zip::ZipArchive<BufReader<File>>,
    name: &str,
) -> Result<Box<dyn bevy::asset::io::Reader>, AssetReaderError> {
    let mut entry = archive.by_name(name).map_err(|err| match err {
        zip::result::ZipError::FileNotFound => {
            AssetReaderError::NotFound(Path::new(name).to_owned())
        }
        zip::result::ZipError::Io(error) => AssetReaderError::Io(error.into()),
        _ => AssetReaderError::Io(std::io::Error::other(err).into()),
    })?;
    let mut bytes = Vec::with_capacity(entry_prealloc(entry.size()));
    entry.read_to_end(&mut bytes)?;
    Ok(Box::new(VecReader::new(bytes)))
}

impl ErasedAssetReader for JarAssetSource {
    fn read<'a>(
        &'a self,
        path: &'a std::path::Path,
    ) -> bevy::tasks::BoxedFuture<
        'a,
        Result<Box<dyn bevy::asset::io::Reader + 'a>, bevy::asset::io::AssetReaderError>,
    > {
        Box::pin(async {
            // JAR entries always use forward slashes, but be defensive about
            // platform-native paths.
            let name = path.to_string_lossy().replace('\\', "/");
            let mut archive = self.acquire()?;
            let result = read_entry(&mut archive, &name);
            self.release(archive);
            result
        })
    }

    fn read_meta<'a>(
        &'a self,
        path: &'a std::path::Path,
    ) -> bevy::tasks::BoxedFuture<
        'a,
        Result<Box<dyn bevy::asset::io::Reader + 'a>, bevy::asset::io::AssetReaderError>,
    > {
        // Wakfu JARs have no Bevy metadata; NotFound selects default loader settings.
        Box::pin(async { Err(bevy::asset::io::AssetReaderError::NotFound(path.to_owned())) })
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a std::path::Path,
    ) -> bevy::tasks::BoxedFuture<
        'a,
        Result<Box<bevy::asset::io::PathStream>, bevy::asset::io::AssetReaderError>,
    > {
        Box::pin(async { Err(bevy::asset::io::AssetReaderError::NotFound(path.to_owned())) })
    }

    fn is_directory<'a>(
        &'a self,
        _path: &'a std::path::Path,
    ) -> bevy::tasks::BoxedFuture<'a, Result<bool, bevy::asset::io::AssetReaderError>> {
        Box::pin(async { Ok(false) })
    }

    fn read_meta_bytes<'a>(
        &'a self,
        path: &'a std::path::Path,
    ) -> bevy::tasks::BoxedFuture<'a, Result<Vec<u8>, bevy::asset::io::AssetReaderError>> {
        Box::pin(async { Err(bevy::asset::io::AssetReaderError::NotFound(path.to_owned())) })
    }
}

#[derive(Debug, Error)]
pub enum AssetError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("decoding error: {0}")]
    Decoding(#[from] byte::Error),
}

#[cfg(test)]
mod tests {
    use bevy::asset::io::{AssetReaderError, Reader as _};

    use super::*;
    use crate::test_support::{TempPath, write_jar};

    fn read_bytes(source: &JarAssetSource, name: &str) -> Result<Vec<u8>, AssetReaderError> {
        bevy::tasks::block_on(async {
            let mut reader = source.read(Path::new(name)).await?;
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await?;
            Ok(bytes)
        })
    }

    #[test]
    fn recognises_chunk_entry_names() {
        assert!(is_chunk_entry_name("12-34_"));
        assert!(is_chunk_entry_name("_"));
        assert!(!is_chunk_entry_name("12-34_data"));
        assert!(!is_chunk_entry_name("gfx/1.tgam"));
    }

    #[test]
    fn entry_prealloc_caps_claimed_entry_sizes() {
        assert_eq!(entry_prealloc(0), 0);
        assert_eq!(entry_prealloc(123), 123);
        assert_eq!(entry_prealloc(u64::MAX), MAX_ENTRY_PREALLOC);
    }

    #[test]
    fn for_each_chunk_entry_skips_other_entries_and_reuses_the_buffer() {
        let archive_path = TempPath::file("chunks", "jar");
        write_jar(
            &archive_path,
            &[
                ("gfx/1.tgam", b"ignored-long-entry"),
                ("1-2_", b"first-chunk"),
                ("3-4_", b"secondchunk"),
            ],
        );
        let mut archive = zip::ZipArchive::new(File::open(&archive_path).unwrap()).unwrap();
        let mut visited = Vec::new();
        let mut first_ptr = None;
        for_each_chunk_entry(&mut archive, |bytes| {
            if let Some(ptr) = first_ptr {
                assert_eq!(ptr, bytes.as_ptr(), "chunk read buffer should be reused");
            } else {
                first_ptr = Some(bytes.as_ptr());
            }
            visited.push(String::from_utf8(bytes.to_vec()).unwrap());
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, ["first-chunk", "secondchunk"]);
    }

    #[test]
    fn reads_entries_and_reuses_pooled_archives() {
        let archive_path = TempPath::file("entries", "jar");
        write_jar(
            &archive_path,
            &[("gfx/1.tgam", b"first"), ("gfx/2.tgam", b"second")],
        );

        let source = JarAssetSource::new(&archive_path).unwrap();
        // Read each entry twice so the second round reuses pooled handles.
        for _ in 0..2 {
            assert_eq!(read_bytes(&source, "gfx/1.tgam").unwrap(), b"first");
            assert_eq!(read_bytes(&source, "gfx/2.tgam").unwrap(), b"second");
        }
        assert!(matches!(
            read_bytes(&source, "gfx/missing.tgam"),
            Err(AssetReaderError::NotFound(_))
        ));
    }

    #[test]
    fn idle_archive_pool_is_bounded() {
        let archive_path = TempPath::file("pool", "jar");
        write_jar(&archive_path, &[]);
        let source = JarAssetSource::new(&archive_path).unwrap();

        // Simulate a burst that opens more handles than the pool should keep.
        let held: Vec<_> = (0..MAX_IDLE_ARCHIVES + 4)
            .map(|_| source.acquire().unwrap())
            .collect();
        assert_eq!(held.len(), MAX_IDLE_ARCHIVES + 4);
        for archive in held {
            source.release(archive);
        }
        assert_eq!(source.idle.lock().unwrap().len(), MAX_IDLE_ARCHIVES);
    }

    #[test]
    fn reopening_a_missing_archive_preserves_not_found_kind() {
        let archive_path = TempPath::file("missing", "jar");
        write_jar(&archive_path, &[("gfx/1.tgam", b"first")]);
        let source = JarAssetSource::new(&archive_path).unwrap();
        drop(archive_path);

        match read_bytes(&source, "gfx/1.tgam") {
            Err(AssetReaderError::Io(err)) => {
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected I/O NotFound, got {other:?}"),
        }
    }

    #[test]
    fn jar_metadata_is_not_found() {
        let archive_path = TempPath::file("metadata", "jar");
        write_jar(&archive_path, &[]);
        let source = JarAssetSource::new(&archive_path).unwrap();
        let path = Path::new("gfx/123.tgam");
        let metadata_error = bevy::tasks::block_on(source.read_meta(path)).err();
        let metadata_bytes = bevy::tasks::block_on(source.read_meta_bytes(path));

        assert_eq!(
            metadata_error,
            Some(AssetReaderError::NotFound(path.to_owned()))
        );
        assert_eq!(
            metadata_bytes,
            Err(AssetReaderError::NotFound(path.to_owned()))
        );
    }
}
