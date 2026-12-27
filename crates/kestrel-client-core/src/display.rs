//! The headset's display panels and the eye size the stream is a share of:
//! the panel's native size per eye where the platform can read it, or else
//! the runtime's recommended view size, which SteamVR changes with its own
//! resolution setting.

use std::fs;
use std::path::PathBuf;

use kestrel_proto::ViewSize;

/// Reads the native size per eye of the headset's display panels. On Linux
/// [`DrmPanels`] reads them from the kernel; other platforms supply their
/// own.
pub trait PanelSource {
    /// The native size per eye of each connected display the platform can
    /// read. Empty if it can read none.
    fn eye_sizes(&self) -> Vec<ViewSize>;
}

/// The MIPI DSI panels the kernel's DRM drivers list in sysfs, as a
/// standalone headset's panels connect. Monitors on DP, HDMI or eDP are left
/// out, because half of a 16:9 monitor has the aspect ratio of many
/// headsets' views.
#[derive(Debug, Clone)]
pub struct DrmPanels {
    root: PathBuf,
}

impl DrmPanels {
    /// The system's displays, in `/sys/class/drm`.
    #[must_use]
    pub fn system() -> Self {
        Self::at("/sys/class/drm")
    }

    /// The displays in a directory laid out as `/sys/class/drm`.
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl PanelSource for DrmPanels {
    /// For each connected DSI connector, the preferred mode of its EDID, or
    /// else the first mode the driver lists, which is the preferred one.
    fn eye_sizes(&self) -> Vec<ViewSize> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut connectors: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("card") && name.contains("-DSI-"))
            })
            .collect();
        connectors.sort();
        connectors
            .iter()
            .filter(|connector| {
                fs::read_to_string(connector.join("status"))
                    .is_ok_and(|status| status.trim() == "connected")
            })
            .filter_map(|connector| {
                let edid = fs::read(connector.join("edid")).unwrap_or_default();
                edid_eye_size(&edid).or_else(|| {
                    let modes = fs::read_to_string(connector.join("modes")).ok()?;
                    modes.lines().next().and_then(mode_eye_size)
                })
            })
            .collect()
    }
}

/// The size per eye of a DRM mode name. `2*2160x2160_120`, as the Steam
/// Frame's DSI connector lists its modes, is two panels of 2160x2160 side
/// by side at 120 Hz, one per eye. A plain mode such as `2880x1600` is one
/// picture that both eyes share side by side.
#[must_use]
pub fn mode_eye_size(mode: &str) -> Option<ViewSize> {
    let (panels, size) = match mode.split_once('*') {
        Some((count, size)) => (count.parse::<u32>().ok()?, size),
        None => (1, mode),
    };
    let (width, rest) = size.split_once('x')?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let height = &rest[..digits];
    let suffix = &rest[digits..];
    if !(suffix.is_empty() || suffix.starts_with(['_', 'i'])) {
        return None;
    }
    let width: u32 = width.parse().ok()?;
    let height: u32 = height.parse().ok()?;
    eye_of(width.checked_mul(panels)?, height)
}

/// The size per eye of an EDID's preferred mode, its first detailed timing
/// descriptor, as one picture that both eyes share side by side.
#[must_use]
pub fn edid_eye_size(edid: &[u8]) -> Option<ViewSize> {
    const HEADER: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];
    if edid.len() < 128 || edid[..8] != HEADER {
        return None;
    }
    let timing = &edid[54..72];
    // A pixel clock of 0 marks a display descriptor, not a timing.
    if timing[0] == 0 && timing[1] == 0 {
        return None;
    }
    let width = u32::from(timing[2]) | (u32::from(timing[4] & 0xf0) << 4);
    let height = u32::from(timing[5]) | (u32::from(timing[7] & 0xf0) << 4);
    eye_of(width, height)
}

/// One eye's half of a picture `width` by `height` that both eyes share.
fn eye_of(width: u32, height: u32) -> Option<ViewSize> {
    let size = ViewSize {
        width: u16::try_from(width / 2).ok()?,
        height: u16::try_from(height).ok()?,
    };
    (size.width > 0 && size.height > 0).then_some(size)
}

/// What the eye size is a share of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EyeBaseSource {
    /// The display panel's native size.
    Panel,
    /// The runtime's recommended view size.
    Runtime,
}

/// The eye size the stream's eye size is a share of: 100%.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EyeBase {
    pub size: ViewSize,
    pub source: EyeBaseSource,
}

/// How far a panel's aspect ratio may differ from the runtime's views' and
/// still count as the headset's.
const ASPECT_TOLERANCE: f64 = 0.1;

impl EyeBase {
    /// The panel among `panels` that is the headset's, or else
    /// `recommended`. A panel whose aspect ratio is not the runtime's
    /// views' is not the headset's. If panels of more than one size remain,
    /// which one is the headset's is not known.
    #[must_use]
    pub fn choose(panels: &[ViewSize], recommended: ViewSize) -> Self {
        let aspect = |size: ViewSize| f64::from(size.width) / f64::from(size.height);
        let wanted = aspect(recommended);
        let mut headset = panels
            .iter()
            .copied()
            .filter(|panel| (aspect(*panel) / wanted - 1.0).abs() <= ASPECT_TOLERANCE);
        match headset.next() {
            Some(panel) if headset.all(|other| other == panel) => Self {
                size: panel,
                source: EyeBaseSource::Panel,
            },
            _ => Self {
                size: recommended,
                source: EyeBaseSource::Runtime,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: ViewSize = ViewSize {
        width: 2160,
        height: 2160,
    };

    const RECOMMENDED: ViewSize = ViewSize {
        width: 1728,
        height: 1728,
    };

    fn size(width: u16, height: u16) -> ViewSize {
        ViewSize { width, height }
    }

    #[test]
    fn the_steam_frames_modes_are_one_panel_per_eye() {
        // The Steam Frame's card0-DSI-1 modes, as read on 2026-11-25.
        for mode in [
            "2*2160x2160_120",
            "2*2160x2160_144",
            "2*2160x2160_108",
            "2*2160x2160_96",
            "2*2160x2160_90",
            "2*2160x2160_80",
            "2*2160x2160_72",
        ] {
            assert_eq!(mode_eye_size(mode), Some(FRAME), "{mode}");
        }
    }

    #[test]
    fn a_plain_mode_is_shared_by_both_eyes() {
        assert_eq!(mode_eye_size("2880x1600"), Some(size(1440, 1600)));
        assert_eq!(mode_eye_size("3664x1920_90"), Some(size(1832, 1920)));
        assert_eq!(mode_eye_size("1920x1080i"), Some(size(960, 1080)));
    }

    #[test]
    fn malformed_modes_have_no_size() {
        for mode in [
            "",
            "2160",
            "x2160",
            "2160x",
            "*2160x2160",
            "2*",
            "2160x2160abc",
            "0x2160",
            "1x2160",
            "200000x2160",
        ] {
            assert_eq!(mode_eye_size(mode), None, "{mode:?}");
        }
    }

    /// An EDID whose first detailed timing is `width` by `height`.
    fn edid(width: u16, height: u16) -> Vec<u8> {
        let mut edid = vec![0; 128];
        edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        let [width_low, width_high] = width.to_le_bytes();
        let [height_low, height_high] = height.to_le_bytes();
        edid[54] = 0x10;
        edid[56] = width_low;
        edid[58] = width_high << 4;
        edid[59] = height_low;
        edid[61] = height_high << 4;
        edid
    }

    #[test]
    fn an_edid_names_its_preferred_mode() {
        assert_eq!(edid_eye_size(&edid(2880, 1600)), Some(size(1440, 1600)));
        let mut descriptor = edid(2880, 1600);
        descriptor[54] = 0;
        assert_eq!(edid_eye_size(&descriptor), None);
        let mut header = edid(2880, 1600);
        header[0] = 1;
        assert_eq!(edid_eye_size(&header), None);
        assert_eq!(edid_eye_size(&edid(2880, 1600)[..100]), None);
    }

    fn connector(root: &std::path::Path, name: &str, status: &str, modes: &str, edid: &[u8]) {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("status"), format!("{status}\n")).unwrap();
        fs::write(dir.join("modes"), modes).unwrap();
        fs::write(dir.join("edid"), edid).unwrap();
    }

    #[test]
    fn drm_lists_connected_dsi_connectors_only() {
        let root = tempfile::tempdir().unwrap();
        connector(
            root.path(),
            "card0-DSI-1",
            "connected",
            "2*2160x2160_120\n2*2160x2160_144\n2*2160x2160_90\n",
            &[],
        );
        connector(root.path(), "card0-Writeback-1", "unknown", "", &[]);
        connector(root.path(), "card0-DSI-2", "disconnected", "", &[]);
        connector(root.path(), "card1-DP-1", "disconnected", "", &[]);
        // Half of it, 1920x2160, is within 2% of a 1440x1600 view.
        connector(
            root.path(),
            "card1-DP-2",
            "connected",
            "3840x2160\n",
            &edid(3840, 2160),
        );
        connector(root.path(), "card1-eDP-1", "connected", "2560x1440\n", &[]);
        connector(
            root.path(),
            "card2-DSI-1",
            "connected",
            "1440x1600\n",
            &edid(2880, 1600),
        );
        fs::create_dir(root.path().join("card0")).unwrap();
        fs::write(root.path().join("version"), "drm 1.1.0\n").unwrap();
        assert_eq!(
            DrmPanels::at(root.path()).eye_sizes(),
            [FRAME, size(1440, 1600)]
        );
        assert_eq!(DrmPanels::at(root.path().join("missing")).eye_sizes(), []);
    }

    #[test]
    fn the_headsets_panel_is_the_base() {
        let base = EyeBase::choose(&[FRAME], RECOMMENDED);
        assert_eq!(base.size, FRAME);
        assert_eq!(base.source, EyeBaseSource::Panel);
        let taller = EyeBase::choose(&[size(1832, 1920)], size(1440, 1584));
        assert_eq!(taller.source, EyeBaseSource::Panel);
    }

    #[test]
    fn without_a_matching_panel_the_runtime_recommends_the_base() {
        let runtime = EyeBase {
            size: RECOMMENDED,
            source: EyeBaseSource::Runtime,
        };
        assert_eq!(EyeBase::choose(&[], RECOMMENDED), runtime);
        // A 2560x1440 desktop monitor, half of it per eye.
        assert_eq!(EyeBase::choose(&[size(1280, 1440)], RECOMMENDED), runtime);
        assert_eq!(
            EyeBase::choose(&[FRAME, size(1800, 1800)], RECOMMENDED),
            runtime
        );
        assert_eq!(
            EyeBase::choose(&[FRAME, size(1280, 1440), FRAME], RECOMMENDED).size,
            FRAME
        );
        assert_eq!(
            EyeBase::choose(&[FRAME], size(0, 0)).source,
            EyeBaseSource::Runtime
        );
    }
}
