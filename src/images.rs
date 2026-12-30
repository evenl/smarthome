//! The images that rooms show: files in the `images/` folder next to
//! `smarthome.toml`, named by their image widgets. The daemon looks them up,
//! `smarthome-web` serves them.

use std::path::{Path, PathBuf};

/// The folder, next to `smarthome.toml`.
pub const IMAGES_DIR: &str = "images";

/// The kinds of file an image can be, and their content types.
const TYPES: [(&str, &str); 6] = [
    ("svg", "image/svg+xml"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
];

/// Tried, in order, for a name without an extension.
const ADDED: [&str; 2] = ["svg", "png"];

/// Whether `name` is a name in the folder: one or two parts (`sun.svg`,
/// `weather/fair_day`) of letters, digits, `_`, `-` and `.`, not starting
/// with a dot. Nothing outside the folder can be named.
pub fn valid_name(name: &str) -> bool {
    let parts: Vec<&str> = name.split('/').collect();
    parts.len() <= 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        })
}

/// The content type of a file name by its extension, if it's an image.
pub fn content_type(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    let extension = extension.to_ascii_lowercase();
    TYPES.iter().find(|(e, _)| *e == extension).map(|(_, t)| *t)
}

/// The file in `folder` that `name` is (adding `.svg` or `.png` when it
/// has no image extension), as a name in the folder, e.g.
/// `weather/fair_day.svg`.
pub fn find(folder: &Path, name: &str) -> Result<String, String> {
    let name = name.trim();
    if !valid_name(name) {
        return Err(format!(
            "\"{name}\" isn't an image name: use letters, digits, _, - and ., \
             and at most one folder, e.g. \"weather/fair_day\""
        ));
    }
    let tries: Vec<String> = if content_type(name).is_some() {
        vec![name.to_string()]
    } else {
        ADDED.iter().map(|e| format!("{name}.{e}")).collect()
    };
    tries
        .iter()
        .find(|n| folder.join(n).is_file())
        .cloned()
        .ok_or_else(|| {
            format!(
                "there is no image {}/{}",
                IMAGES_DIR,
                if tries.len() == 1 {
                    tries[0].clone()
                } else {
                    format!("{name}.svg or .png")
                }
            )
        })
}

/// The file to serve for a name asked for by a browser.
pub fn path(folder: &Path, name: &str) -> Option<(PathBuf, &'static str)> {
    if !valid_name(name) {
        return None;
    }
    Some((folder.join(name), content_type(name)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_in_the_folder() {
        assert!(valid_name("sun.svg"));
        assert!(valid_name("weather/fair_day"));
        assert!(valid_name("weather/lightrain.png"));
        for bad in [
            "",
            "../smarthome.toml",
            "a/../b",
            "/etc/passwd",
            ".hidden",
            "a/b/c",
            "a b",
            "a\\b",
            "a//b",
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(path(Path::new("x"), "../smarthome.toml").is_none());
        assert!(path(Path::new("x"), "notes.txt").is_none());
        assert_eq!(path(Path::new("x"), "a/b.SVG").unwrap().1, "image/svg+xml");
    }

    #[test]
    fn a_name_finds_its_file() {
        let dir = std::env::temp_dir().join(format!("smarthome-images-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("weather")).unwrap();
        std::fs::write(dir.join("weather/fair_day.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("weather/cloudy.png"), "png").unwrap();
        std::fs::write(dir.join("lamp.jpg"), "jpg").unwrap();
        assert_eq!(
            find(&dir, "weather/fair_day").unwrap(),
            "weather/fair_day.svg"
        );
        assert_eq!(find(&dir, "weather/cloudy").unwrap(), "weather/cloudy.png");
        assert_eq!(find(&dir, " lamp.jpg ").unwrap(), "lamp.jpg");
        assert_eq!(
            find(&dir, "weather/snow").unwrap_err(),
            "there is no image images/weather/snow.svg or .png"
        );
        assert_eq!(
            find(&dir, "lamp.png").unwrap_err(),
            "there is no image images/lamp.png"
        );
        assert!(
            find(&dir, "../x")
                .unwrap_err()
                .contains("isn't an image name")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
