//! Colors shared by the visual views (map, flame chart, types, age, timeline).
//!
//! Tiles and bars are filled with 24-bit colors so neighbors can be told apart by shade; the
//! meaning of each hue is the same everywhere: green safe, red in use, blue recently used,
//! amber needs review.

use bclean_model::{EphemeralKind, ItemStatus};
use bmux_tui::style::Color;

use crate::analysis::Family;

/// An RGB color.
pub type Rgb = (u8, u8, u8);

/// Safe to clean.
pub const SAFE: Rgb = (64, 170, 90);
/// In use by a process.
pub const IN_USE: Rgb = (200, 70, 70);
/// Used within the idle window.
pub const RECENT: Rgb = (70, 120, 200);
/// Needs a decision.
pub const REVIEW: Rgb = (200, 160, 50);
/// Not reclaimable.
pub const PLAIN: Rgb = (92, 98, 110);
/// A directory frame.
pub const FRAME: Rgb = (44, 48, 56);
/// Summarized (never listed) directories.
pub const SUMMARIZED: Rgb = (110, 104, 92);

/// The color of a status.
#[must_use]
pub const fn status(status: ItemStatus) -> Rgb {
    match status {
        ItemStatus::Safe => SAFE,
        ItemStatus::InUse => IN_USE,
        ItemStatus::Recent => RECENT,
        ItemStatus::Review => REVIEW,
    }
}

/// The color of a file family.
#[must_use]
pub const fn family(family: Family) -> Rgb {
    match family {
        Family::Video => (186, 85, 160),
        Family::Audio => (150, 100, 200),
        Family::Images => (220, 120, 70),
        Family::Archives => (200, 170, 60),
        Family::DiskImages => (210, 80, 80),
        Family::Documents => (80, 160, 210),
        Family::Code => (90, 180, 120),
        Family::Binaries => (120, 120, 200),
        Family::Databases => (60, 170, 170),
        Family::Logs => (150, 150, 110),
        Family::Fonts => (170, 130, 110),
        Family::Other => PLAIN,
        Family::Summarized => SUMMARIZED,
    }
}

/// The color of an ephemeral kind (`None`: durable or unclassified).
#[must_use]
pub const fn kind(kind: Option<EphemeralKind>) -> Rgb {
    match kind {
        Some(EphemeralKind::BuildArtifact) => (200, 110, 60),
        Some(EphemeralKind::Dependencies) => (120, 110, 200),
        Some(EphemeralKind::PackageCache | EphemeralKind::ToolCache) => (60, 160, 170),
        Some(EphemeralKind::BrowserCache) => (80, 140, 200),
        Some(EphemeralKind::Temp | EphemeralKind::Log | EphemeralKind::CrashDump) => (170, 150, 80),
        Some(EphemeralKind::Container | EphemeralKind::VmImage | EphemeralKind::Simulator) => {
            (190, 80, 120)
        }
        Some(_) => (150, 90, 170),
        None => PLAIN,
    }
}

/// Fresh to old: teal through amber to red, by an age bucket (0 newest .. 5 oldest).
#[must_use]
pub const fn age(bucket: usize) -> Rgb {
    match bucket {
        0 => (60, 170, 160),
        1 => (90, 160, 110),
        2 => (150, 160, 80),
        3 => (200, 150, 60),
        4 => (210, 110, 60),
        _ => (190, 70, 70),
    }
}

/// `color` scaled by `factor` (below 1 darker, above 1 lighter).
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to u8
pub fn shade(color: Rgb, factor: f64) -> Rgb {
    let scale = |c: u8| {
        let v = f64::from(c) * factor;
        let v = if factor > 1.0 {
            // Lighten toward white instead of clipping one channel.
            (255.0 - f64::from(c)).mul_add(factor - 1.0, f64::from(c))
        } else {
            v
        };
        v.round().clamp(0.0, 255.0) as u8
    };
    (scale(color.0), scale(color.1), scale(color.2))
}

/// Mixes `a` and `b` (`t` = 0 is `a`, 1 is `b`).
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to u8
pub fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| {
        (f64::from(y) - f64::from(x))
            .mul_add(t, f64::from(x))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// A terminal color.
#[must_use]
pub const fn rgb(color: Rgb) -> Color {
    Color::Rgb(color.0, color.1, color.2)
}

/// Text that reads on `background`: near-black on light colors, white on dark.
#[must_use]
pub fn text_on(background: Rgb) -> Color {
    let luma = 0.114f64.mul_add(
        f64::from(background.2),
        0.587f64.mul_add(f64::from(background.1), 0.299 * f64::from(background.0)),
    );
    if luma > 150.0 {
        Color::Rgb(20, 20, 24)
    } else {
        Color::Rgb(240, 240, 240)
    }
}

/// A small stable variation per name (0.88 ..= 1.12), so neighboring tiles of one color
/// differ in shade.
#[must_use]
pub fn jitter(name: &str) -> f64 {
    let hash = name.bytes().fold(2_166_136_261_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16_777_619)
    });
    0.88 + f64::from(hash % 25) / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shading_and_mixing_stay_in_range() {
        assert_eq!(shade((100, 200, 50), 0.5), (50, 100, 25));
        assert_eq!(shade((0, 0, 0), 2.0), (255, 255, 255));
        assert_eq!(mix((0, 0, 0), (200, 100, 50), 0.5), (100, 50, 25));
        let j = jitter("target");
        assert!((0.88..=1.12).contains(&j));
        assert_eq!(text_on((250, 250, 250)), Color::Rgb(20, 20, 24));
    }
}
