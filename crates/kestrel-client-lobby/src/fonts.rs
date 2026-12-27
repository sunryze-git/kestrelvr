//! The lobby's fonts, read at run time: Adwaita Sans and Adwaita Mono where
//! they are found, else `DejaVu` Sans, `DejaVu` Sans Bold and `DejaVu` Sans
//! Mono. `SteamOS` ships Adwaita, and Steam Linux Runtime 4 shows the host's
//! fonts in `/run/host/fonts`. The runtime itself ships `DejaVu` in
//! `/usr/share/fonts/truetype/dejavu`, Debian's path for `fonts-dejavu-core`.
//! Fonts that are not files in a directory, such as APK assets, are passed
//! as bytes to [`Fonts::from_bytes`].
//! egui's own fonts are left out, so their licences do not apply to the
//! client.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{env, fs, io};

use egui::epaint::text::VariationCoords;
use egui::{FontData, FontDefinitions, FontFamily, FontTweak};

/// Where `SteamOS`'s Adwaita fonts are inside Steam Linux Runtime 4.
pub const HOST_ADWAITA_DIR: &str = "/run/host/fonts/Adwaita";

/// Where `DejaVu` is inside Steam Linux Runtime 4 and on Debian.
pub const DEFAULT_FONT_DIR: &str = "/usr/share/fonts/truetype/dejavu";

/// Names the one directory to read the fonts from, such as the Nix dev
/// shell's Adwaita package.
pub const FONT_DIR_VAR: &str = "KESTREL_FONT_DIR";

const ADWAITA_SANS: &str = "AdwaitaSans-Regular.ttf";
const ADWAITA_MONO: &str = "AdwaitaMono-Regular.ttf";
const DEJAVU_REGULAR: &str = "DejaVuSans.ttf";
const DEJAVU_BOLD: &str = "DejaVuSans-Bold.ttf";
const DEJAVU_MONO: &str = "DejaVuSansMono.ttf";

/// Adwaita Sans is a variable font. These are the weights of its regular
/// and bold faces.
const REGULAR_WEIGHT: f32 = 400.0;
const BOLD_WEIGHT: f32 = 700.0;

/// The family name of the bold face.
pub const BOLD_FAMILY: &str = "bold";

/// No directory held a complete set of fonts.
#[derive(Debug, thiserror::Error)]
#[error(
    "cannot read the lobby's fonts from {}: {source}; set {FONT_DIR_VAR} to a directory with \
     {ADWAITA_SANS} and {ADWAITA_MONO}, or with {DEJAVU_REGULAR}, {DEJAVU_BOLD} and {DEJAVU_MONO}",
    path.display()
)]
pub struct FontError {
    path: PathBuf,
    source: io::Error,
}

/// The faces the lobby draws with.
#[derive(Clone)]
enum Faces {
    /// One variable font for regular and bold text.
    Adwaita { sans: Vec<u8>, mono: Vec<u8> },
    DejaVu {
        regular: Vec<u8>,
        bold: Vec<u8>,
        mono: Vec<u8>,
    },
}

/// The lobby's fonts.
#[derive(Clone)]
pub struct Fonts {
    faces: Faces,
}

impl std::fmt::Debug for Fonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fonts").finish_non_exhaustive()
    }
}

impl Fonts {
    /// Reads the fonts from [`FONT_DIR_VAR`]'s directory if it is set, else
    /// from `/run/host/fonts/Adwaita`, else from [`DEFAULT_FONT_DIR`].
    ///
    /// # Errors
    ///
    /// Fails if no directory holds a complete set.
    pub fn load() -> Result<Self, FontError> {
        if let Some(dir) = env::var_os(FONT_DIR_VAR) {
            return Self::from_dir(Path::new(&dir));
        }
        Self::from_dir(Path::new(HOST_ADWAITA_DIR))
            .or_else(|_| Self::from_dir(Path::new(DEFAULT_FONT_DIR)))
    }

    /// The fonts for a test, or `None` with a note on stderr when
    /// [`FONT_DIR_VAR`] is unset and neither default directory has them, as
    /// outside the dev shell.
    #[cfg(test)]
    pub(crate) fn for_test() -> Option<Self> {
        match Self::load() {
            Ok(fonts) => Some(fonts),
            Err(error) if env::var_os(FONT_DIR_VAR).is_none() => {
                eprintln!("skipped: {error}");
                None
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Reads Adwaita from `dir`, or else `DejaVu`.
    ///
    /// # Errors
    ///
    /// Fails if `dir` holds neither set. The error names the first file of
    /// `DejaVu` that is missing.
    pub fn from_dir(dir: &Path) -> Result<Self, FontError> {
        let read = |name: &str| {
            let path = dir.join(name);
            fs::read(&path).map_err(|source| FontError { path, source })
        };
        let adwaita = || -> Result<Faces, FontError> {
            Ok(Faces::Adwaita {
                sans: read(ADWAITA_SANS)?,
                mono: read(ADWAITA_MONO)?,
            })
        };
        let dejavu = || -> Result<Faces, FontError> {
            Ok(Faces::DejaVu {
                regular: read(DEJAVU_REGULAR)?,
                bold: read(DEJAVU_BOLD)?,
                mono: read(DEJAVU_MONO)?,
            })
        };
        let faces = adwaita().or_else(|_| dejavu())?;
        Ok(Self { faces })
    }

    /// `DejaVu` from the contents of `DejaVuSans.ttf`, `DejaVuSans-Bold.ttf`
    /// and `DejaVuSansMono.ttf`.
    #[must_use]
    pub fn from_bytes(regular: Vec<u8>, bold: Vec<u8>, mono: Vec<u8>) -> Self {
        Self {
            faces: Faces::DejaVu {
                regular,
                bold,
                mono,
            },
        }
    }

    /// egui's font definitions with only these fonts.
    #[must_use]
    pub fn definitions(&self) -> FontDefinitions {
        let data = match &self.faces {
            Faces::Adwaita { sans, mono } => [
                weighted(sans, REGULAR_WEIGHT),
                weighted(sans, BOLD_WEIGHT),
                FontData::from_owned(mono.clone()),
            ],
            Faces::DejaVu {
                regular,
                bold,
                mono,
            } => [
                FontData::from_owned(regular.clone()),
                FontData::from_owned(bold.clone()),
                FontData::from_owned(mono.clone()),
            ],
        };
        let mut fonts = FontDefinitions::empty();
        for (name, data) in ["regular", "bold", "mono"].into_iter().zip(data) {
            fonts.font_data.insert(name.to_owned(), Arc::new(data));
        }
        fonts
            .families
            .insert(FontFamily::Proportional, vec!["regular".to_owned()]);
        fonts
            .families
            .insert(FontFamily::Monospace, vec!["mono".to_owned()]);
        fonts.families.insert(
            FontFamily::Name(BOLD_FAMILY.into()),
            vec!["bold".to_owned()],
        );
        fonts
    }
}

/// A variable font at weight `weight`.
fn weighted(font: &[u8], weight: f32) -> FontData {
    FontData::from_owned(font.to_vec()).tweak(FontTweak {
        coords: VariationCoords::new([(b"wght", weight)]),
        ..FontTweak::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_each_font_has_its_bytes(fonts: &Fonts) {
        let definitions = fonts.definitions();
        for name in ["regular", "bold", "mono"] {
            assert_eq!(definitions.font_data[name].bytes(), name.as_bytes());
        }
        assert_eq!(
            definitions.families[&FontFamily::Name(BOLD_FAMILY.into())],
            ["bold"]
        );
    }

    #[test]
    fn from_bytes_keeps_each_font_in_its_role() {
        let fonts = Fonts::from_bytes(b"regular".to_vec(), b"bold".to_vec(), b"mono".to_vec());
        assert_each_font_has_its_bytes(&fonts);
    }

    #[test]
    fn from_dir_reads_each_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        for (file, contents) in [
            (DEJAVU_REGULAR, "regular"),
            (DEJAVU_BOLD, "bold"),
            (DEJAVU_MONO, "mono"),
        ] {
            fs::write(dir.path().join(file), contents).expect("a font file");
        }
        assert_each_font_has_its_bytes(&Fonts::from_dir(dir.path()).expect("the fonts"));
    }

    #[test]
    fn from_dir_names_the_missing_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        fs::write(dir.path().join(DEJAVU_REGULAR), "regular").expect("a font file");
        let error = Fonts::from_dir(dir.path()).expect_err("the bold font is missing");
        assert_eq!(error.path, dir.path().join(DEJAVU_BOLD));
    }
}
