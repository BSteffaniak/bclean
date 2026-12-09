//! Space-filling layouts: a squarified treemap and an icicle (flame) chart.
//!
//! Both are pure functions of sizes and a rectangle, so they are unit-tested without a
//! terminal. Coordinates are `f64` while laying out and snapped to whole cells at the end,
//! with edges rounded the same way on both sides so neighbors never overlap or leave gaps.

/// A rectangle in layout space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FRect {
    /// Left.
    pub x: f64,
    /// Top.
    pub y: f64,
    /// Width.
    pub w: f64,
    /// Height.
    pub h: f64,
}

impl FRect {
    /// Creates a rectangle.
    #[must_use]
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    /// Area.
    #[must_use]
    pub fn area(&self) -> f64 {
        self.w * self.h
    }

    /// Snaps to whole cells: `(x, y, width, height)`, possibly empty.
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to u16
    pub fn cells(&self) -> (u16, u16, u16, u16) {
        let snap = |v: f64| v.round().clamp(0.0, f64::from(u16::MAX)) as u16;
        let (x0, y0) = (snap(self.x), snap(self.y));
        let (x1, y1) = (snap(self.x + self.w), snap(self.y + self.h));
        (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    }
}

/// Squarified treemap (Bruls, Huizing, van Wijk) of `sizes` inside `rect`.
///
/// Returns one rectangle per size in the same order (largest first gives the best aspect
/// ratios). Zero sizes get empty rectangles.
#[must_use]
#[allow(clippy::cast_precision_loss)] // sizes become areas
pub fn squarify(sizes: &[u64], rect: FRect) -> Vec<FRect> {
    let mut out = vec![FRect::new(rect.x, rect.y, 0.0, 0.0); sizes.len()];
    let total: f64 = sizes.iter().map(|&s| s as f64).sum();
    if total <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return out;
    }
    let scale = rect.area() / total;
    let areas: Vec<f64> = sizes.iter().map(|&s| s as f64 * scale).collect();
    let mut free = rect;
    let mut start = 0;
    while start < areas.len() {
        if areas[start] <= 0.0 {
            start += 1;
            continue;
        }
        let side = free.w.min(free.h);
        let mut end = start + 1;
        let mut row_sum = areas[start];
        while end < areas.len() && areas[end] > 0.0 {
            let next_sum = row_sum + areas[end];
            if worst(&areas[start..=end], next_sum, side) > worst(&areas[start..end], row_sum, side)
            {
                break;
            }
            row_sum = next_sum;
            end += 1;
        }
        // Lay the row along the shorter side.
        if free.w >= free.h {
            let width = if free.h > 0.0 { row_sum / free.h } else { 0.0 };
            let mut y = free.y;
            for (i, area) in areas[start..end].iter().enumerate() {
                let height = if width > 0.0 { area / width } else { 0.0 };
                out[start + i] = FRect::new(free.x, y, width, height);
                y += height;
            }
            free = FRect::new(free.x + width, free.y, (free.w - width).max(0.0), free.h);
        } else {
            let height = if free.w > 0.0 { row_sum / free.w } else { 0.0 };
            let mut x = free.x;
            for (i, area) in areas[start..end].iter().enumerate() {
                let width = if height > 0.0 { area / height } else { 0.0 };
                out[start + i] = FRect::new(x, free.y, width, height);
                x += width;
            }
            free = FRect::new(free.x, free.y + height, free.w, (free.h - height).max(0.0));
        }
        start = end;
    }
    out
}

/// The worst aspect ratio of a row of `areas` summing to `sum` laid along `side`.
fn worst(areas: &[f64], sum: f64, side: f64) -> f64 {
    let (min, max) = areas
        .iter()
        .fold((f64::MAX, 0.0_f64), |(lo, hi), &a| (lo.min(a), hi.max(a)));
    if sum <= 0.0 || min <= 0.0 {
        return f64::MAX;
    }
    let side2 = side * side;
    let sum2 = sum * sum;
    (side2 * max / sum2).max(sum2 / (side2 * min))
}

/// Splits `width` cells among `sizes` proportionally (an icicle row), returning
/// `(offset, width)` per size; sizes too small for a cell get width 0.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn partition(sizes: &[u64], total: u64, width: u16) -> Vec<(u16, u16)> {
    let total = total.max(sizes.iter().sum::<u64>()).max(1) as f64;
    let mut offset = 0.0_f64;
    sizes
        .iter()
        .map(|&s| {
            let start = offset.round() as u16;
            offset = (s as f64 / total).mul_add(f64::from(width), offset);
            let end = (offset.round() as u16).min(width);
            (start, end.saturating_sub(start))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(rects: &[FRect]) -> f64 {
        rects.iter().map(FRect::area).sum()
    }

    #[test]
    fn squarify_fills_the_rectangle_in_proportion() {
        let rect = FRect::new(0.0, 0.0, 60.0, 20.0);
        let sizes = [600, 300, 200, 100, 0];
        let out = squarify(&sizes, rect);
        assert!((covered(&out) - rect.area()).abs() < 1e-6);
        assert!((out[0].area() / rect.area() - 0.5).abs() < 1e-9);
        assert_eq!(out[4].area(), 0.0);
        for r in &out[..4] {
            assert!(r.x >= -1e-9 && r.y >= -1e-9);
            assert!(r.x + r.w <= 60.0 + 1e-9 && r.y + r.h <= 20.0 + 1e-9);
        }
        // Tiles are reasonably square, not slivers.
        let aspect = out[0].w.max(out[0].h) / out[0].w.min(out[0].h);
        assert!(aspect < 3.5, "{aspect}");
    }

    #[test]
    fn snapped_neighbors_share_edges() {
        let out = squarify(&[5, 3, 2], FRect::new(0.0, 0.0, 10.0, 3.0));
        let cells: Vec<_> = out.iter().map(FRect::cells).collect();
        let area: u32 = cells
            .iter()
            .map(|(_, _, w, h)| u32::from(*w) * u32::from(*h))
            .sum();
        assert_eq!(area, 30);
    }

    #[test]
    fn partition_splits_a_row() {
        assert_eq!(
            partition(&[50, 30, 20], 100, 10),
            vec![(0, 5), (5, 3), (8, 2)]
        );
        assert_eq!(partition(&[1, 99], 100, 10), vec![(0, 0), (0, 10)]);
        assert_eq!(partition(&[], 0, 10), Vec::<(u16, u16)>::new());
    }
}
