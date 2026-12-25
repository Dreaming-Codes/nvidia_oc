use gpui::WindowAppearance;
use std::{env, fs, path::PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Theme {
    Light,
    Dark,
}

fn preference_path() -> Option<PathBuf> {
    let dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(dir.join("nvidia_oc/theme"))
}

impl Theme {
    pub fn load(appearance: WindowAppearance) -> Self {
        let saved = preference_path().and_then(|path| fs::read_to_string(path).ok());
        Self::resolve(saved.as_deref(), appearance)
    }

    fn resolve(saved: Option<&str>, appearance: WindowAppearance) -> Self {
        match saved.map(str::trim) {
            Some("dark") => Self::Dark,
            Some("light") => Self::Light,
            _ => match appearance {
                WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::Dark,
                _ => Self::Light,
            },
        }
    }

    pub fn toggle(&mut self) {
        *self = match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::Light,
        };
        if let Some(path) = preference_path() {
            let name = match self {
                Self::Dark => "dark",
                Self::Light => "light",
            };
            if let Err(e) =
                fs::create_dir_all(path.parent().unwrap()).and_then(|_| fs::write(path, name))
            {
                eprintln!("Could not save theme preference. {e}");
            }
        }
    }

    pub fn colors(self) -> &'static Palette {
        match self {
            Self::Light => &LIGHT,
            Self::Dark => &DARK,
        }
    }
}

pub struct Palette {
    pub background: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub on_accent: u32,
    pub rule: u32,
    pub field: u32,
    pub changed: u32,
    pub changed_border: u32,
    pub track: u32,
    pub switch_off: u32,
    pub hover: u32,
    pub primary_hover: u32,
    pub error: u32,
}

const LIGHT: Palette = Palette {
    background: 0xf8faf9,
    text: 0x142e34,
    muted: 0x536b70,
    accent: 0x007969,
    on_accent: 0xffffff,
    rule: 0xd9e2e1,
    field: 0xffffff,
    changed: 0xe4f6f0,
    changed_border: 0x87c9b9,
    track: 0xd6e1e0,
    switch_off: 0x8da3a6,
    hover: 0xe4eeed,
    primary_hover: 0x006a5d,
    error: 0xb23223,
};

const DARK: Palette = Palette {
    background: 0x101b20,
    text: 0xe7f2f2,
    muted: 0xa2b9bf,
    accent: 0x5de3c5,
    on_accent: 0x092922,
    rule: 0x304249,
    field: 0x1b2b32,
    changed: 0x153831,
    changed_border: 0x377b6c,
    track: 0x395058,
    switch_off: 0x667e86,
    hover: 0x22353c,
    primary_hover: 0x85f3d9,
    error: 0xff9f90,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn use_desktop_appearance_until_the_user_chooses() {
        use WindowAppearance::*;
        assert_eq!(Theme::resolve(None, Dark), Theme::Dark);
        assert_eq!(Theme::resolve(Some("invalid"), VibrantLight), Theme::Light);
        assert_eq!(Theme::resolve(Some("light"), VibrantDark), Theme::Light);
        assert_eq!(Theme::resolve(Some("dark\n"), Light), Theme::Dark);
    }
}
