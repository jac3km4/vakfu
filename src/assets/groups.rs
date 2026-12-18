use std::io::{Read, Seek};

use byte::BytesExt;
use byte::ctx::LittleEndian;

use super::{AssetError, read_archive_entry};

/// Upper bound on the visibility matrix size, guarding against malformed
/// headers. `Vec<bool>` is bit-packed, so this caps the allocation at 2 MiB.
const MAX_TABLE_LEN: usize = 1 << 24;

/// Indoor/outdoor group visibility parsed from `WorldGroupManager`.
///
/// The file stores a square matrix of group keys: for a given "from" group key
/// (the group the camera or player is in), it lists the group keys that remain
/// visible. `layer_visible(0, key)` mirrors the reference's outdoor default of
/// `key <= 0`.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupVisibility {
    layer_count: usize,
    visible: Vec<bool>,
}

impl GroupVisibility {
    /// Parses the `WorldGroupManager` binary layout.
    ///
    /// Layout (little endian):
    /// - `layer_count`: `u16`, one less than the real count
    /// - `count`: `u16`
    /// - per entry: `from` (`i16`), `layer_count` (`i16`), then that many
    ///   visible group keys (`i16`)
    pub fn parse(bytes: &[u8]) -> Result<Self, byte::Error> {
        let offset = &mut 0;
        let layer_count = usize::from(bytes.read::<u16>(offset, LittleEndian)?) + 1;
        let table_len = layer_count
            .checked_mul(layer_count)
            .filter(|&len| len <= MAX_TABLE_LEN)
            .ok_or(byte::Error::BadInput {
                err: "group visibility table too large",
            })?;
        let count = bytes.read::<u16>(offset, LittleEndian)?;

        let mut visible = vec![false; table_len];
        for _ in 0..count {
            let from = bytes.read::<i16>(offset, LittleEndian)?;
            let layers = bytes.read::<i16>(offset, LittleEndian)?;
            if layers < 0 {
                return Err(byte::Error::BadInput {
                    err: "negative group layer count",
                });
            }
            let from_idx = usize::from(from.unsigned_abs());
            let row = (from_idx < layer_count).then_some(from_idx * layer_count);
            for _ in 0..layers {
                let layer = bytes.read::<i16>(offset, LittleEndian)?;
                let layer_idx = usize::from(layer.unsigned_abs());
                if let Some(row) = row
                    && layer_idx < layer_count
                {
                    visible[row + layer_idx] = true;
                }
            }
        }

        Ok(Self {
            layer_count,
            visible,
        })
    }

    /// Loads `groups.lib` from an already-open map gfx archive.
    ///
    /// The game configuration declares
    /// `groupsFile=jar:file:./contents/maps/gfx/%d.jar!/groups.lib`, so the
    /// visibility table lives in the same per-map jar as the map chunks. The
    /// caller opens that archive once and shares it with the chunk reader.
    pub fn load_from_archive<R: Read + Seek>(
        archive: &mut zip::ZipArchive<R>,
    ) -> Result<Option<Self>, AssetError> {
        let Some(bytes) = read_archive_entry(archive, "groups.lib")? else {
            return Ok(None);
        };
        Ok(Some(Self::parse(&bytes)?))
    }

    /// Returns whether `layer` (a group key) is visible from `from`.
    pub fn layer_visible(&self, from: i32, layer: i32) -> bool {
        if from == 0 {
            return layer <= 0;
        }
        let Ok(from) = usize::try_from(from.unsigned_abs()) else {
            return false;
        };
        let Ok(layer) = usize::try_from(layer.unsigned_abs()) else {
            return false;
        };
        if from >= self.layer_count || layer >= self.layer_count {
            return false;
        }
        self.visible[from * self.layer_count + layer]
    }

    /// Returns the number of group keys in the visibility matrix.
    pub fn layer_count(&self) -> usize {
        self.layer_count
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::path::Path;

    use super::*;
    use crate::test_support::{TempPath, write_jar};

    fn push_u16(buf: &mut Vec<u8>, value: u16) {
        buf.extend_from_slice(&value.to_le_bytes());
    }

    fn push_i16(buf: &mut Vec<u8>, value: i16) {
        buf.extend_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn parses_visibility_matrix_and_outdoor_rule() {
        let mut bytes = Vec::new();
        push_u16(&mut bytes, 2); // layer_count -> 3
        push_u16(&mut bytes, 1); // one entry
        push_i16(&mut bytes, 1); // from group
        push_i16(&mut bytes, 2); // two visible groups
        push_i16(&mut bytes, 0);
        push_i16(&mut bytes, -2);

        let visibility = GroupVisibility::parse(&bytes).unwrap();
        assert_eq!(visibility.layer_count(), 3);
        assert!(visibility.layer_visible(1, 0));
        assert!(visibility.layer_visible(1, -2));
        assert!(!visibility.layer_visible(1, 1));

        // `Math.abs(from)` is used, so negative from values share a row.
        assert!(visibility.layer_visible(-1, 0));
        assert!(!visibility.layer_visible(2, 0));

        // The reference special-cases `from == 0` to `layer <= 0`.
        assert!(visibility.layer_visible(0, 0));
        assert!(visibility.layer_visible(0, -7));
        assert!(!visibility.layer_visible(0, 1));
    }

    #[test]
    fn rejects_oversized_tables_and_truncated_data() {
        // 65536 x 65536 exceeds the guard.
        let mut bytes = Vec::new();
        push_u16(&mut bytes, u16::MAX);
        push_u16(&mut bytes, 0);
        assert!(GroupVisibility::parse(&bytes).is_err());

        // Declares two layers but ends before providing them.
        let mut bytes = Vec::new();
        push_u16(&mut bytes, 0); // layer_count -> 1
        push_u16(&mut bytes, 1);
        push_i16(&mut bytes, 1);
        push_i16(&mut bytes, 2);
        assert!(GroupVisibility::parse(&bytes).is_err());
    }

    fn empty_visibility() -> Vec<u8> {
        let mut bytes = Vec::new();
        push_u16(&mut bytes, 0); // layer_count -> 1
        push_u16(&mut bytes, 0); // no entries
        bytes
    }

    #[test]
    fn out_of_range_layers_do_not_bleed_between_rows() {
        // layer_count -> 3; setting (from=1, layer=3) must not land on row 2.
        let mut bytes = Vec::new();
        push_u16(&mut bytes, 2);
        push_u16(&mut bytes, 1);
        push_i16(&mut bytes, 1);
        push_i16(&mut bytes, 1);
        push_i16(&mut bytes, 3);

        let visibility = GroupVisibility::parse(&bytes).unwrap();
        assert_eq!(visibility.layer_count(), 3);
        assert!(!visibility.layer_visible(2, 0));
        assert!(!visibility.layer_visible(1, 3));
    }

    #[test]
    fn layer_visible_bounds_large_and_negative_keys() {
        let visibility = GroupVisibility::parse(&empty_visibility()).unwrap();
        assert!(!visibility.layer_visible(i32::MIN, i32::MAX));
        assert!(!visibility.layer_visible(i32::MAX, i32::MIN));
        assert!(!visibility.layer_visible(2000, 0));
        assert!(!visibility.layer_visible(1, 1));
    }

    #[test]
    fn rejects_negative_layer_counts_and_skips_out_of_range_rows() {
        let mut bytes = Vec::new();
        push_u16(&mut bytes, 0); // layer_count -> 1
        push_u16(&mut bytes, 1);
        push_i16(&mut bytes, 1);
        push_i16(&mut bytes, -1);
        assert!(matches!(
            GroupVisibility::parse(&bytes),
            Err(byte::Error::BadInput { .. })
        ));

        // An out-of-range `from` row is ignored instead of indexing the matrix.
        let mut bytes = Vec::new();
        push_u16(&mut bytes, 0);
        push_u16(&mut bytes, 1);
        push_i16(&mut bytes, 2);
        push_i16(&mut bytes, 1);
        push_i16(&mut bytes, 0);
        let visibility = GroupVisibility::parse(&bytes).unwrap();
        assert!(!visibility.layer_visible(1, 0));
        assert!(!visibility.layer_visible(2, 0));
    }

    fn open_groups(path: &Path) -> Result<Option<GroupVisibility>, AssetError> {
        let file = File::open(path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        GroupVisibility::load_from_archive(&mut archive)
    }

    fn write_groups_jar(prefix: &str, entries: &[(&str, &[u8])]) -> TempPath {
        let root = TempPath::dir(prefix);
        let gfx = root.join("gfx");
        std::fs::create_dir_all(&gfx).unwrap();
        write_jar(&gfx.join("42.jar"), entries);
        root
    }

    #[test]
    fn loads_groups_lib_from_the_map_jar() {
        let root = write_groups_jar("groups-jar", &[("groups.lib", &empty_visibility())]);
        let jar = root.join("gfx").join("42.jar");

        let visibility = open_groups(&jar).unwrap().unwrap();
        assert_eq!(visibility.layer_count(), 1);
    }

    #[test]
    fn missing_groups_lib_is_not_an_error() {
        let root = write_groups_jar("groups-missing", &[("map", &[])]);
        let jar = root.join("gfx").join("42.jar");

        assert!(open_groups(&jar).unwrap().is_none());
    }

    #[test]
    fn malformed_groups_lib_reports_a_decode_error() {
        let root = write_groups_jar("groups-malformed", &[("groups.lib", &[0, 0, 1])]);
        let jar = root.join("gfx").join("42.jar");

        assert!(matches!(open_groups(&jar), Err(AssetError::Decoding(_))));
    }
}
