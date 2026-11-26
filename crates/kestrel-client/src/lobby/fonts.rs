//! The lobby's fonts: `DejaVu` Sans, `DejaVu` Sans Bold and `DejaVu` Sans Mono,
//! read at run time. Steam Linux Runtime 4 ships them in
//! `/usr/share/fonts/truetype/dejavu`, Debian's path for `fonts-dejavu-core`.
//! Fonts that are not files in a directory, such as APK assets, are passed
//! as bytes to [`Fonts::from_bytes`].
//! egui's own fonts are left out, so their licences do not apply to the
//! client.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{env, fs, io};

use egui::{FontData, FontDefinitions, FontFamily};

/// Where the fonts are inside Steam Linux Runtime 4 and on Debian.
pub const DEFAULT_FONT_DIR: &str = "/usr/share/fonts/truetype/dejavu";

/// Names another directory that holds the three files, such as the Nix dev
/// shell's `DejaVu` package.
pub const FONT_DIR_VAR: &str = "KESTREL_FONT_DIR";

const REGULAR: &str = "DejaVuSans.ttf";
const BOLD: &str = "DejaVuSans-Bold.ttf";
const MONO: &str = "DejaVuSansMono.ttf";

/// The family name of the bold face.
pub const BOLD_FAMILY: &str = "bold";

/// A font file could not be read.
#[derive(Debug, thiserror::Error)]
#[error(
    "cannot read the lobby's font {}: {source}; set {FONT_DIR_VAR} to a directory with \
     {REGULAR}, {BOLD} and {MONO}",
    path.display()
)]
pub struct FontError {
    path: PathBuf,
    source: io::Error,
}

/// The three fonts.
#[derive(Clone)]
pub struct Fonts {
    regular: Vec<u8>,
    bold: Vec<u8>,
    mono: Vec<u8>,
}

impl std::fmt::Debug for Fonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fonts").finish_non_exhaustive()
    }
}

impl Fonts {
    /// Reads the fonts from [`FONT_DIR_VAR`]'s directory if it is set, else
    /// from [`DEFAULT_FONT_DIR`].
    ///
    /// # Errors
    ///
    /// Fails if a file cannot be read.
    pub fn load() -> Result<Self, FontError> {
        let dir = env::var_os(FONT_DIR_VAR)
            .map_or_else(|| PathBuf::from(DEFAULT_FONT_DIR), PathBuf::from);
        Self::from_dir(&dir)
    }

    /// The fonts for a test, or `None` with a note on stderr when
    /// [`FONT_DIR_VAR`] is unset and [`DEFAULT_FONT_DIR`] lacks them, as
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

    /// Reads the fonts from `dir`.
    ///
    /// # Errors
    ///
    /// Fails if a file cannot be read.
    pub fn from_dir(dir: &Path) -> Result<Self, FontError> {
        let read = |name: &str| {
            let path = dir.join(name);
            fs::read(&path).map_err(|source| FontError { path, source })
        };
        Ok(Self::from_bytes(read(REGULAR)?, read(BOLD)?, read(MONO)?))
    }

    /// The fonts from the contents of `DejaVuSans.ttf`,
    /// `DejaVuSans-Bold.ttf` and `DejaVuSansMono.ttf`.
    #[must_use]
    pub fn from_bytes(regular: Vec<u8>, bold: Vec<u8>, mono: Vec<u8>) -> Self {
        Self {
            regular,
            bold,
            mono,
        }
    }

    /// egui's font definitions with only these fonts.
    #[must_use]
    pub fn definitions(&self) -> FontDefinitions {
        let mut fonts = FontDefinitions::empty();
        for (name, data) in [
            ("regular", &self.regular),
            ("bold", &self.bold),
            ("mono", &self.mono),
        ] {
            fonts.font_data.insert(
                name.to_owned(),
                Arc::new(FontData::from_owned(data.clone())),
            );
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
        for (file, contents) in [(REGULAR, "regular"), (BOLD, "bold"), (MONO, "mono")] {
            fs::write(dir.path().join(file), contents).expect("a font file");
        }
        assert_each_font_has_its_bytes(&Fonts::from_dir(dir.path()).expect("the fonts"));
    }

    #[test]
    fn from_dir_names_the_missing_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        fs::write(dir.path().join(REGULAR), "regular").expect("a font file");
        let error = Fonts::from_dir(dir.path()).expect_err("the bold font is missing");
        assert_eq!(error.path, dir.path().join(BOLD));
    }
}
