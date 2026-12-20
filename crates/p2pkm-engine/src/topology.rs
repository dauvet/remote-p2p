use p2pkm_proto::{PeerId, RemoteDisplayRect, ScreenEdge};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerDisplayNode {
    pub peer_id: PeerId,
    pub hostname: String,
    /// Position in the Virtual Unified Desktop (logical points).
    pub canvas_x: f32,
    pub canvas_y: f32,
    /// Logical width/height on the canvas.
    pub logical_w: f32,
    pub logical_h: f32,
    /// Native OS physical pixel dimensions & DPI scale factor.
    pub physical_w: u32,
    pub physical_h: u32,
    pub scale_factor: f32,
    /// Top-left origin of the machine's virtual desktop in OS coordinates (can be negative on multi-monitor setups).
    #[serde(default)]
    pub origin_x: i32,
    #[serde(default)]
    pub origin_y: i32,
}

impl PeerDisplayNode {
    /// Returns `(min_x, min_y, max_x, max_y)` in native OS coordinates (inclusive bounds).
    pub fn physical_bounds(&self) -> (i32, i32, i32, i32) {
        let min_x = self.origin_x;
        let min_y = self.origin_y;
        let max_x = self.origin_x + (self.physical_w as i32 - 1).max(0);
        let max_y = self.origin_y + (self.physical_h as i32 - 1).max(0);
        (min_x, min_y, max_x, max_y)
    }

    /// Converts a local OS physical coordinate `(phys_x, phys_y)` into canvas logical coordinates.
    pub fn physical_to_canvas(&self, phys_x: i32, phys_y: i32) -> (f32, f32) {
        let lx = phys_x as f32 / self.scale_factor;
        let ly = phys_y as f32 / self.scale_factor;
        (self.canvas_x + lx, self.canvas_y + ly)
    }

    /// Converts an incoming `entry_edge` and `edge_ratio` in `[0.0, 1.0]` into local OS physical pixels.
    pub fn entry_to_physical(&self, entry_edge: ScreenEdge, ratio: f32) -> (i32, i32) {
        let r = ratio.clamp(0.0, 1.0);
        let max_x = (self.physical_w as i32 - 2).max(0);
        let max_y = (self.physical_h as i32 - 2).max(0);
        let (lx, ly) = match entry_edge {
            ScreenEdge::Left => (1, ((r * max_y as f32).round() as i32).clamp(0, max_y)),
            ScreenEdge::Right => (max_x, ((r * max_y as f32).round() as i32).clamp(0, max_y)),
            ScreenEdge::Top => (((r * max_x as f32).round() as i32).clamp(0, max_x), 1),
            ScreenEdge::Bottom => (((r * max_x as f32).round() as i32).clamp(0, max_x), max_y),
        };
        (self.origin_x + lx, self.origin_y + ly)
    }

    /// Maps an incoming `(entry_edge, ratio)` onto the actual physical display(s) forming
    /// `entry_edge`, avoiding invisible dead-zones on L-shaped / portrait+landscape setups
    /// with negative coordinates (e.g. horizontal primary `(0,0 2560x1440)` + vertical secondary `(2560,-1111 1440x2560)`).
    pub fn entry_to_physical_for_displays(
        &self,
        entry_edge: ScreenEdge,
        ratio: f32,
        displays: &[RemoteDisplayRect],
    ) -> (i32, i32) {
        if displays.is_empty() {
            return self.entry_to_physical(entry_edge, ratio);
        }
        let r = ratio.clamp(0.0, 1.0);
        let pt = match entry_edge {
            ScreenEdge::Left => {
                let edge_x = displays.iter().map(|d| d.x).min().unwrap_or(self.origin_x);
                let mut min_y = i32::MAX;
                let mut max_y = i32::MIN;
                for d in displays.iter().filter(|d| d.x <= edge_x + 32) {
                    min_y = min_y.min(d.y);
                    max_y = max_y.max(d.y + d.height as i32 - 2);
                }
                if min_y > max_y {
                    return self.entry_to_physical(entry_edge, ratio);
                }
                let span = (max_y - min_y).max(0);
                let y = min_y + ((r * span as f32).round() as i32).clamp(0, span);
                (edge_x + 1, y)
            }
            ScreenEdge::Right => {
                let edge_r = displays
                    .iter()
                    .map(|d| d.x + d.width as i32)
                    .max()
                    .unwrap_or(self.origin_x + self.physical_w as i32);
                let mut min_y = i32::MAX;
                let mut max_y = i32::MIN;
                for d in displays
                    .iter()
                    .filter(|d| d.x + d.width as i32 >= edge_r - 32)
                {
                    min_y = min_y.min(d.y);
                    max_y = max_y.max(d.y + d.height as i32 - 2);
                }
                if min_y > max_y {
                    return self.entry_to_physical(entry_edge, ratio);
                }
                let span = (max_y - min_y).max(0);
                let y = min_y + ((r * span as f32).round() as i32).clamp(0, span);
                (edge_r - 2, y)
            }
            ScreenEdge::Top => {
                let edge_y = displays.iter().map(|d| d.y).min().unwrap_or(self.origin_y);
                let mut min_x = i32::MAX;
                let mut max_x = i32::MIN;
                for d in displays.iter().filter(|d| d.y <= edge_y + 32) {
                    min_x = min_x.min(d.x);
                    max_x = max_x.max(d.x + d.width as i32 - 2);
                }
                if min_x > max_x {
                    return self.entry_to_physical(entry_edge, ratio);
                }
                let span = (max_x - min_x).max(0);
                let x = min_x + ((r * span as f32).round() as i32).clamp(0, span);
                (x, edge_y + 1)
            }
            ScreenEdge::Bottom => {
                let edge_b = displays
                    .iter()
                    .map(|d| d.y + d.height as i32)
                    .max()
                    .unwrap_or(self.origin_y + self.physical_h as i32);
                let mut min_x = i32::MAX;
                let mut max_x = i32::MIN;
                for d in displays
                    .iter()
                    .filter(|d| d.y + d.height as i32 >= edge_b - 32)
                {
                    min_x = min_x.min(d.x);
                    max_x = max_x.max(d.x + d.width as i32 - 2);
                }
                if min_x > max_x {
                    return self.entry_to_physical(entry_edge, ratio);
                }
                let span = (max_x - min_x).max(0);
                let x = min_x + ((r * span as f32).round() as i32).clamp(0, span);
                (x, edge_b - 2)
            }
        };
        clamp_point_to_rects(pt.0, pt.1, displays)
    }
}

/// Clamps `(x, y)` to the nearest valid pixel inside `displays`.
pub fn clamp_point_to_rects(x: i32, y: i32, displays: &[RemoteDisplayRect]) -> (i32, i32) {
    if displays.is_empty() {
        return (x, y);
    }
    let mut best = (x, y);
    let mut best_dist = i64::MAX;
    for d in displays {
        let min_x = d.x;
        let min_y = d.y;
        let max_x = (d.x + d.width as i32 - 1).max(min_x);
        let max_y = (d.y + d.height as i32 - 1).max(min_y);
        let cx = x.clamp(min_x, max_x);
        let cy = y.clamp(min_y, max_y);
        if cx == x && cy == y {
            return (x, y);
        }
        let dx = (cx - x) as i64;
        let dy = (cy - y) as i64;
        let dist = dx * dx + dy * dy;
        if dist < best_dist {
            best_dist = dist;
            best = (cx, cy);
        }
    }
    best
}

#[inline]
fn point_in_any_rect(x: i32, y: i32, displays: &[RemoteDisplayRect]) -> bool {
    displays.iter().any(|d| {
        x >= d.x
            && x < d.x + d.width as i32
            && y >= d.y
            && y < d.y + d.height as i32
    })
}

#[inline]
fn containing_or_nearest_rect(
    x: i32,
    y: i32,
    displays: &[RemoteDisplayRect],
) -> Option<&RemoteDisplayRect> {
    let mut best = None;
    let mut best_dist = i64::MAX;
    for d in displays {
        let min_x = d.x;
        let min_y = d.y;
        let max_x = (d.x + d.width as i32 - 1).max(min_x);
        let max_y = (d.y + d.height as i32 - 1).max(min_y);
        let cx = x.clamp(min_x, max_x);
        let cy = y.clamp(min_y, max_y);
        if cx == x && cy == y {
            return Some(d);
        }
        let dx = (cx - x) as i64;
        let dy = (cy - y) as i64;
        let dist = dx * dx + dy * dy;
        if dist < best_dist {
            best_dist = dist;
            best = Some(d);
        }
    }
    best
}

/// Returns `true` once the controlled cursor has moved >24px away from its entry boundary.
pub fn has_left_entry_zone(
    cx: i32,
    cy: i32,
    entry_edge: ScreenEdge,
    bounds: (i32, i32, i32, i32),
    displays: &[RemoteDisplayRect],
) -> bool {
    if let Some(d) = containing_or_nearest_rect(cx, cy, displays) {
        let d_right = (d.x + d.width as i32 - 1).max(d.x);
        let d_bottom = (d.y + d.height as i32 - 1).max(d.y);
        match entry_edge {
            ScreenEdge::Left => cx > d.x + 24 || point_in_any_rect(d.x - 2, cy, displays),
            ScreenEdge::Right => cx < d_right - 24 || point_in_any_rect(d_right + 2, cy, displays),
            ScreenEdge::Top => cy > d.y + 24 || point_in_any_rect(cx, d.y - 2, displays),
            ScreenEdge::Bottom => {
                cy < d_bottom - 24 || point_in_any_rect(cx, d_bottom + 2, displays)
            }
        }
    } else {
        let (min_x, min_y, max_x, max_y) = bounds;
        match entry_edge {
            ScreenEdge::Left => cx > min_x + 24,
            ScreenEdge::Right => cx < max_x - 24,
            ScreenEdge::Top => cy > min_y + 24,
            ScreenEdge::Bottom => cy < max_y - 24,
        }
    }
}

/// Evaluates return-edge overshoot across arbitrary L-shaped / multi-monitor topologies:
/// - `Some(excess)` when pushing outward against an exposed outer monitor edge (no adjacent display beyond it),
/// - `None` when not pushing against an exposed return edge (`*is_away` tells whether to reset accumulated overshoot).
pub fn evaluate_return_edge_push(
    cx: i32,
    cy: i32,
    prev: (i32, i32),
    dx: i32,
    dy: i32,
    entry_edge: ScreenEdge,
    bounds: (i32, i32, i32, i32),
    displays: &[RemoteDisplayRect],
) -> (Option<i32>, bool) {
    let (px, py) = prev;
    if let Some(d) = containing_or_nearest_rect(cx, cy, displays) {
        let d_right = (d.x + d.width as i32 - 1).max(d.x);
        let d_bottom = (d.y + d.height as i32 - 1).max(d.y);
        match entry_edge {
            ScreenEdge::Left => {
                let exposed = !point_in_any_rect(d.x - 2, cy, displays);
                if exposed && cx <= d.x + 1 && dx < 0 {
                    (Some((d.x - (px + dx)).max(0)), false)
                } else {
                    (None, !exposed || cx > d.x + 4)
                }
            }
            ScreenEdge::Right => {
                let exposed = !point_in_any_rect(d_right + 2, cy, displays);
                if exposed && cx >= d_right - 1 && dx > 0 {
                    (Some(((px + dx) - d_right).max(0)), false)
                } else {
                    (None, !exposed || cx < d_right - 4)
                }
            }
            ScreenEdge::Top => {
                let exposed = !point_in_any_rect(cx, d.y - 2, displays);
                if exposed && cy <= d.y + 1 && dy < 0 {
                    (Some((d.y - (py + dy)).max(0)), false)
                } else {
                    (None, !exposed || cy > d.y + 4)
                }
            }
            ScreenEdge::Bottom => {
                let exposed = !point_in_any_rect(cx, d_bottom + 2, displays);
                if exposed && cy >= d_bottom - 1 && dy > 0 {
                    (Some(((py + dy) - d_bottom).max(0)), false)
                } else {
                    (None, !exposed || cy < d_bottom - 4)
                }
            }
        }
    } else {
        let (min_x, min_y, max_x, max_y) = bounds;
        match entry_edge {
            ScreenEdge::Left if cx <= min_x + 1 && dx < 0 => {
                (Some((min_x - (px + dx)).max(0)), false)
            }
            ScreenEdge::Right if cx >= max_x - 1 && dx > 0 => {
                (Some(((px + dx) - max_x).max(0)), false)
            }
            ScreenEdge::Top if cy <= min_y + 1 && dy < 0 => {
                (Some((min_y - (py + dy)).max(0)), false)
            }
            ScreenEdge::Bottom if cy >= max_y - 1 && dy > 0 => {
                (Some(((py + dy) - max_y).max(0)), false)
            }
            _ => {
                let away = match entry_edge {
                    ScreenEdge::Left => cx > min_x + 4,
                    ScreenEdge::Right => cx < max_x - 4,
                    ScreenEdge::Top => cy > min_y + 4,
                    ScreenEdge::Bottom => cy < max_y - 4,
                };
                (None, away)
            }
        }
    }
}

/// Computes the logical `(width, height)` of the monitor(s) forming `entry_edge` on a peer,
/// so edge crossing ratios align cleanly with the actual facing monitor instead of an offset portrait monitor behind it.
pub fn facing_peer_logical_size(
    entry_edge: ScreenEdge,
    fallback_logical_w: u32,
    fallback_logical_h: u32,
    displays: &[RemoteDisplayRect],
) -> (f32, f32) {
    let fw = (fallback_logical_w as f32).max(1.0);
    let fh = (fallback_logical_h as f32).max(1.0);
    if displays.len() <= 1 {
        return (fw, fh);
    }
    match entry_edge {
        ScreenEdge::Left => {
            let edge_x = displays.iter().map(|d| d.x).min().unwrap_or(0);
            let mut min_y = i32::MAX;
            let mut max_y = i32::MIN;
            let mut scale = 1.0_f32;
            for d in displays.iter().filter(|d| d.x <= edge_x + 32) {
                min_y = min_y.min(d.y);
                max_y = max_y.max(d.y + d.height as i32);
                if d.is_primary || scale == 1.0 {
                    scale = (d.scale_factor_x100 as f32 / 100.0).max(0.5);
                }
            }
            if max_y > min_y {
                (fw, ((max_y - min_y) as f32 / scale).max(1.0))
            } else {
                (fw, fh)
            }
        }
        ScreenEdge::Right => {
            let edge_r = displays
                .iter()
                .map(|d| d.x + d.width as i32)
                .max()
                .unwrap_or(0);
            let mut min_y = i32::MAX;
            let mut max_y = i32::MIN;
            let mut scale = 1.0_f32;
            for d in displays
                .iter()
                .filter(|d| d.x + d.width as i32 >= edge_r - 32)
            {
                min_y = min_y.min(d.y);
                max_y = max_y.max(d.y + d.height as i32);
                if d.is_primary || scale == 1.0 {
                    scale = (d.scale_factor_x100 as f32 / 100.0).max(0.5);
                }
            }
            if max_y > min_y {
                (fw, ((max_y - min_y) as f32 / scale).max(1.0))
            } else {
                (fw, fh)
            }
        }
        ScreenEdge::Top => {
            let edge_y = displays.iter().map(|d| d.y).min().unwrap_or(0);
            let mut min_x = i32::MAX;
            let mut max_x = i32::MIN;
            let mut scale = 1.0_f32;
            for d in displays.iter().filter(|d| d.y <= edge_y + 32) {
                min_x = min_x.min(d.x);
                max_x = max_x.max(d.x + d.width as i32);
                if d.is_primary || scale == 1.0 {
                    scale = (d.scale_factor_x100 as f32 / 100.0).max(0.5);
                }
            }
            if max_x > min_x {
                (((max_x - min_x) as f32 / scale).max(1.0), fh)
            } else {
                (fw, fh)
            }
        }
        ScreenEdge::Bottom => {
            let edge_b = displays
                .iter()
                .map(|d| d.y + d.height as i32)
                .max()
                .unwrap_or(0);
            let mut min_x = i32::MAX;
            let mut max_x = i32::MIN;
            let mut scale = 1.0_f32;
            for d in displays
                .iter()
                .filter(|d| d.y + d.height as i32 >= edge_b - 32)
            {
                min_x = min_x.min(d.x);
                max_x = max_x.max(d.x + d.width as i32);
                if d.is_primary || scale == 1.0 {
                    scale = (d.scale_factor_x100 as f32 / 100.0).max(0.5);
                }
            }
            if max_x > min_x {
                (((max_x - min_x) as f32 / scale).max(1.0), fh)
            } else {
                (fw, fh)
            }
        }
    }
}

/// Computes the outgoing remote pointer speed multiplier combining user `base_speed` (`0.5..3.5`)
/// with automatic Retina / multi-monitor 2K/4K physical-pixel span compensation when `adaptive` is enabled.
pub fn compute_effective_mouse_scale(
    local: &PeerDisplayNode,
    local_displays: &[RemoteDisplayRect],
    remote_phys_w: u32,
    remote_phys_h: u32,
    remote_displays: &[RemoteDisplayRect],
    base_speed: f32,
    adaptive: bool,
) -> f64 {
    let base = (base_speed as f64).clamp(0.3, 4.0);
    if !adaptive {
        return base;
    }

    let local_primary_diag = local_displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| local_displays.first())
        .map(|d| {
            let sf = (d.scale_factor_x100 as f64 / 100.0).max(0.5);
            let lw = d.width as f64 / sf;
            let lh = d.height as f64 / sf;
            lw.hypot(lh)
        })
        .unwrap_or_else(|| (local.logical_w as f64).hypot(local.logical_h as f64))
        .max(400.0);

    let remote_total_diag = (remote_phys_w.max(1) as f64).hypot(remote_phys_h.max(1) as f64);
    let remote_primary_diag = remote_displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| remote_displays.first())
        .map(|d| (d.width.max(1) as f64).hypot(d.height.max(1) as f64))
        .unwrap_or(remote_total_diag);

    let remote_eff_diag = if remote_displays.len() > 1 {
        0.75 * remote_primary_diag + 0.25 * remote_total_diag
    } else {
        remote_primary_diag
    };

    let adaptive_boost = (remote_eff_diag / local_primary_diag).clamp(1.0, 2.8);
    (base * adaptive_boost).clamp(0.3, 5.0)
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgeCrossing {
    pub target_peer: PeerId,
    pub entry_edge: ScreenEdge,
    pub edge_ratio: f32,
}

#[derive(Default)]
pub struct VirtualDesktop {
    pub nodes: Vec<PeerDisplayNode>,
}

impl VirtualDesktop {
    pub fn new(nodes: Vec<PeerDisplayNode>) -> Self {
        Self { nodes }
    }

    /// Detects if a cursor at `(phys_x, phys_y)` on `source_peer` has hit an edge adjacent to another peer.
    /// Tolerance in logical pixels (e.g. `2.0`) handles Windows/macOS edge clamping.
    pub fn detect_edge_crossing(
        &self,
        source_peer: PeerId,
        phys_x: i32,
        phys_y: i32,
        tolerance_logical: f32,
    ) -> Option<EdgeCrossing> {
        let src = self.nodes.iter().find(|n| n.peer_id == source_peer)?;
        let lx = phys_x as f32 / src.scale_factor;
        let ly = phys_y as f32 / src.scale_factor;
        let (cx, cy) = src.physical_to_canvas(phys_x, phys_y);

        // Determine which edge of `src` was hit
        let hit_edge = if lx <= tolerance_logical {
            Some(ScreenEdge::Left)
        } else if lx >= src.logical_w - tolerance_logical - 1.0 {
            Some(ScreenEdge::Right)
        } else if ly <= tolerance_logical {
            Some(ScreenEdge::Top)
        } else if ly >= src.logical_h - tolerance_logical - 1.0 {
            Some(ScreenEdge::Bottom)
        } else {
            None
        }?;

        for dst in &self.nodes {
            if dst.peer_id == source_peer {
                continue;
            }
            match hit_edge {
                ScreenEdge::Right => {
                    // dst must be immediately to the right of src
                    if (dst.canvas_x - (src.canvas_x + src.logical_w)).abs() <= 16.0 {
                        let overlap_start = src.canvas_y.max(dst.canvas_y);
                        let overlap_end =
                            (src.canvas_y + src.logical_h).min(dst.canvas_y + dst.logical_h);
                        if cy >= overlap_start && cy <= overlap_end && overlap_end > overlap_start {
                            let ratio = (cy - dst.canvas_y) / dst.logical_h;
                            return Some(EdgeCrossing {
                                target_peer: dst.peer_id,
                                entry_edge: ScreenEdge::Left,
                                edge_ratio: ratio.clamp(0.0, 1.0),
                            });
                        }
                    }
                }
                ScreenEdge::Left => {
                    if ((dst.canvas_x + dst.logical_w) - src.canvas_x).abs() <= 16.0 {
                        let overlap_start = src.canvas_y.max(dst.canvas_y);
                        let overlap_end =
                            (src.canvas_y + src.logical_h).min(dst.canvas_y + dst.logical_h);
                        if cy >= overlap_start && cy <= overlap_end && overlap_end > overlap_start {
                            let ratio = (cy - dst.canvas_y) / dst.logical_h;
                            return Some(EdgeCrossing {
                                target_peer: dst.peer_id,
                                entry_edge: ScreenEdge::Right,
                                edge_ratio: ratio.clamp(0.0, 1.0),
                            });
                        }
                    }
                }
                ScreenEdge::Bottom => {
                    if (dst.canvas_y - (src.canvas_y + src.logical_h)).abs() <= 16.0 {
                        let overlap_start = src.canvas_x.max(dst.canvas_x);
                        let overlap_end =
                            (src.canvas_x + src.logical_w).min(dst.canvas_x + dst.logical_w);
                        if cx >= overlap_start && cx <= overlap_end && overlap_end > overlap_start {
                            let ratio = (cx - dst.canvas_x) / dst.logical_w;
                            return Some(EdgeCrossing {
                                target_peer: dst.peer_id,
                                entry_edge: ScreenEdge::Top,
                                edge_ratio: ratio.clamp(0.0, 1.0),
                            });
                        }
                    }
                }
                ScreenEdge::Top => {
                    if ((dst.canvas_y + dst.logical_h) - src.canvas_y).abs() <= 16.0 {
                        let overlap_start = src.canvas_x.max(dst.canvas_x);
                        let overlap_end =
                            (src.canvas_x + src.logical_w).min(dst.canvas_x + dst.logical_w);
                        if cx >= overlap_start && cx <= overlap_end && overlap_end > overlap_start {
                            let ratio = (cx - dst.canvas_x) / dst.logical_w;
                            return Some(EdgeCrossing {
                                target_peer: dst.peer_id,
                                entry_edge: ScreenEdge::Bottom,
                                edge_ratio: ratio.clamp(0.0, 1.0),
                            });
                        }
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retina_mac_to_4k_windows_dpi_scaling_crossing() {
        let mac_id = [1u8; 16];
        let win_id = [2u8; 16];

        // MacBook 14" Retina: 1512x982 logical (scale 1.0 in CGDisplayBounds)
        let mac = PeerDisplayNode {
            peer_id: mac_id,
            hostname: "MacBook".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        // Windows 4K @ 150% DPI: 3840x2160 physical -> 2560x1440 logical
        let win = PeerDisplayNode {
            peer_id: win_id,
            hostname: "Win4K".into(),
            canvas_x: 1512.0,
            canvas_y: 0.0,
            logical_w: 2560.0,
            logical_h: 1440.0,
            physical_w: 3840,
            physical_h: 2160,
            scale_factor: 1.5,
            origin_x: 0,
            origin_y: 0,
        };

        let desktop = VirtualDesktop::new(vec![mac, win.clone()]);

        // Cursor hits right edge of Mac at y = 491 (50% of Mac height)
        let crossing = desktop
            .detect_edge_crossing(mac_id, 1511, 491, 2.0)
            .expect("must detect crossing to Win4K");

        assert_eq!(crossing.target_peer, win_id);
        assert_eq!(crossing.entry_edge, ScreenEdge::Left);
        // 491 / 1440 ≈ 0.341
        assert!((crossing.edge_ratio - (491.0 / 1440.0)).abs() < 0.01);

        let (wx, wy) = win.entry_to_physical(crossing.entry_edge, crossing.edge_ratio);
        assert_eq!(wx, 1);
        // 0.341 * 2158 ≈ 736 physical pixels on 4K screen
        assert!((wy - 736).abs() <= 2);
    }

    #[test]
    fn return_crossing_from_4k_windows_left_edge_to_mac() {
        let mac_id = [1u8; 16];
        let win_id = [2u8; 16];
        let mac = PeerDisplayNode {
            peer_id: mac_id,
            hostname: "MacBook".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let win = PeerDisplayNode {
            peer_id: win_id,
            hostname: "Win4K".into(),
            canvas_x: 1512.0,
            canvas_y: 0.0,
            logical_w: 2560.0,
            logical_h: 1440.0,
            physical_w: 3840,
            physical_h: 2160,
            scale_factor: 1.5,
            origin_x: 0,
            origin_y: 0,
        };
        let desktop = VirtualDesktop::new(vec![mac, win]);

        // On Win4K at physical (0, 736) -> logical (0, 490.67) -> hits Left edge back to Mac
        let crossing = desktop
            .detect_edge_crossing(win_id, 0, 736, 2.0)
            .expect("must cross back to Mac");
        assert_eq!(crossing.target_peer, mac_id);
        assert_eq!(crossing.entry_edge, ScreenEdge::Right);
        assert!((crossing.edge_ratio - 0.5).abs() < 0.01);
    }

    #[test]
    fn tall_host_4000x2560_crosses_left_at_lower_half() {
        let host_id = [1u8; 16];
        let mac_id = [2u8; 16];
        let host = PeerDisplayNode {
            peer_id: host_id,
            hostname: "DAUVETTINY".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 4000.0,
            logical_h: 2560.0,
            physical_w: 4000,
            physical_h: 2560,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let mac = PeerDisplayNode {
            peer_id: mac_id,
            hostname: "p2pkm-node".into(),
            canvas_x: -1920.0,
            canvas_y: 0.0,
            logical_w: 1920.0,
            logical_h: 2560.0,
            physical_w: 1920,
            physical_h: 2560,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let desktop = VirtualDesktop::new(vec![host, mac]);
        let crossing = desktop
            .detect_edge_crossing(host_id, 0, 2000, 2.0)
            .expect("must cross left even in lower half y=2000");
        assert_eq!(crossing.target_peer, mac_id);
        assert_eq!(crossing.entry_edge, ScreenEdge::Right);
        assert!((crossing.edge_ratio - (2000.0 / 2560.0)).abs() < 0.01);
    }

    #[test]
    fn dual_monitor_negative_origin_maps_bounds_and_entry_correctly() {
        // Mac with 2 monitors: external 1920x1080 on the left (-1920..0) + built-in 1440x900 (0..1440)
        let mac = PeerDisplayNode {
            peer_id: [2u8; 16],
            hostname: "MacDual".into(),
            canvas_x: 1920.0,
            canvas_y: 0.0,
            logical_w: 3360.0,
            logical_h: 1080.0,
            physical_w: 3360,
            physical_h: 1080,
            scale_factor: 1.0,
            origin_x: -1920,
            origin_y: 0,
        };
        assert_eq!(mac.physical_bounds(), (-1920, 0, 1439, 1079));
        let (ex, ey) = mac.entry_to_physical(ScreenEdge::Left, 0.5);
        assert_eq!(ex, -1919);
        assert!((ey - 539).abs() <= 1);
        let (rx, ry) = mac.entry_to_physical(ScreenEdge::Right, 0.5);
        assert_eq!(rx, 1438);
        assert!((ry - 539).abs() <= 1);
    }

    #[test]
    fn l_shaped_dual_2k_portrait_negative_y_entry_and_return_edges() {
        // Exact real-world layout from DAUVETTINY:
        // Monitor #0 (Landscape primary): x=0, y=0, 2560x1440
        // Monitor #1 (Portrait secondary): x=2560, y=-1111, 1440x2560
        let rects = vec![
            RemoteDisplayRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor_x100: 100,
                is_primary: true,
            },
            RemoteDisplayRect {
                x: 2560,
                y: -1111,
                width: 1440,
                height: 2560,
                scale_factor_x100: 100,
                is_primary: false,
            },
        ];
        let win = PeerDisplayNode {
            peer_id: [7u8; 16],
            hostname: "DAUVETTINY".into(),
            canvas_x: 1512.0,
            canvas_y: 0.0,
            logical_w: 4000.0,
            logical_h: 2560.0,
            physical_w: 4000,
            physical_h: 2560,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: -1111,
        };
        let bounds = win.physical_bounds();

        // Entering Left edge at 30% MUST land inside Monitor #0 (y in 0..1438), NOT y = -343 void!
        let (ex, ey) = win.entry_to_physical_for_displays(ScreenEdge::Left, 0.3, &rects);
        assert_eq!(ex, 1);
        assert!(ey >= 0 && ey < 1440, "expected y inside Monitor #0, got {ey}");

        // Pushing Left at Monitor #1's middle seam (x=2560, y=500) crosses into Monitor #0 (NOT return!)
        let (push_mid, _) = evaluate_return_edge_push(
            2560,
            500,
            (2560, 500),
            -40,
            0,
            ScreenEdge::Left,
            bounds,
            &rects,
        );
        assert_eq!(push_mid, None);

        // Pushing Left at Monitor #1's exposed upper portrait edge (x=2560, y=-500) MUST trigger return overshoot!
        let (push_top_portrait, _) = evaluate_return_edge_push(
            2560,
            -500,
            (2560, -500),
            -45,
            0,
            ScreenEdge::Left,
            bounds,
            &rects,
        );
        assert_eq!(push_top_portrait, Some(45));

        // Adaptive mouse scale from 1512x982 Retina Mac -> dual-2K 4000x2560 Windows boosts ~1.88x
        let mac = PeerDisplayNode {
            peer_id: [1u8; 16],
            hostname: "Mac".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let scale = compute_effective_mouse_scale(&mac, &[], 4000, 2560, &rects, 1.0, true);
        assert!(scale > 1.80 && scale < 1.96, "expected ~1.88x adaptive scale, got {scale}");
    }
}
