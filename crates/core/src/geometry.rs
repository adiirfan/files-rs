//! Responsive Holo layout metrics: slide-out sidebar on phones, pinned
//! sidebar on landscape/tablet/foldable screens.

pub type R4 = (f32, f32, f32, f32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Insets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

impl Default for Insets {
    fn default() -> Insets {
        Insets { top: 0.0, bottom: 0.0, left: 0.0, right: 0.0 }
    }
}

pub fn inside(r: R4, x: f32, y: f32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

/// Screens wider than this (in dp) pin the Holo sidebar permanently on the left.
pub const WIDE_DP: f32 = 680.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutMetrics {
    pub screen_w: f32,
    pub screen_h: f32,
    pub d: f32,
    pub insets: Insets,
    /// True when the sidebar stays pinned beside the main content pane.
    pub pinned_sidebar: bool,
    pub sidebar_w: f32,
    /// Main content column (right of sidebar when pinned, full width otherwise).
    pub main_x: f32,
    pub main_w: f32,
    pub header: R4,
    pub path_bar: R4,
    pub search_bar: R4,
    pub transfer_bar: R4,
    pub content: R4,
    pub clipboard_bar: R4,
    pub bottom_bar: R4,
    pub row_h: f32,
    pub grid_cols: usize,
    pub grid_cell_w: f32,
    pub grid_cell_h: f32,
}

impl LayoutMetrics {
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        screen_w: f32,
        screen_h: f32,
        d: f32,
        insets: Insets,
        has_path: bool,
        has_search: bool,
        has_transfer: bool,
        has_clipboard: bool,
        has_bottom_bar: bool,
    ) -> LayoutMetrics {
        let usable_w = (screen_w - insets.left - insets.right).max(1.0);
        let pinned_sidebar = usable_w / d.max(0.5) >= WIDE_DP;
        let sidebar_w = if pinned_sidebar {
            (260.0 * d).min(usable_w * 0.34)
        } else {
            (280.0 * d).min(usable_w * 0.82)
        };
        let main_x = insets.left + if pinned_sidebar { sidebar_w } else { 0.0 };
        let main_w = (screen_w - main_x - insets.right).max(1.0);

        let mut y = insets.top;
        let header_h = 56.0 * d;
        let header = (main_x, y, main_w, header_h);
        y += header_h;

        let path_h = if has_path { 34.0 * d } else { 0.0 };
        let path_bar = (main_x, y, main_w, path_h);
        y += path_h;

        let search_h = if has_search { 48.0 * d } else { 0.0 };
        let search_bar = (main_x, y, main_w, search_h);
        y += search_h;

        let transfer_h = if has_transfer { 44.0 * d } else { 0.0 };
        let transfer_bar = (main_x, y, main_w, transfer_h);
        y += transfer_h;

        let mut bottom = screen_h - insets.bottom;
        let bottom_h = if has_bottom_bar { 48.0 * d } else { 0.0 };
        bottom -= bottom_h;
        let bottom_bar = (main_x, bottom, main_w, bottom_h);

        let clip_h = if has_clipboard { 52.0 * d } else { 0.0 };
        bottom -= clip_h;
        let clipboard_bar = (main_x, bottom, main_w, clip_h);

        let content_h = (bottom - y).max(0.0);
        let content = (main_x, y, main_w, content_h);

        let row_h = 64.0 * d;
        let pad = 12.0 * d;
        let grid_cols = (((main_w - 2.0 * pad) / (116.0 * d)).floor() as usize).clamp(3, 8);
        let gap = 8.0 * d;
        let grid_cell_w = ((main_w - 2.0 * pad - gap * (grid_cols - 1) as f32) / grid_cols as f32).max(40.0);
        let grid_cell_h = 112.0 * d;

        LayoutMetrics {
            screen_w,
            screen_h,
            d,
            insets,
            pinned_sidebar,
            sidebar_w,
            main_x,
            main_w,
            header,
            path_bar,
            search_bar,
            transfer_bar,
            content,
            clipboard_bar,
            bottom_bar,
            row_h,
            grid_cols,
            grid_cell_w,
            grid_cell_h,
        }
    }

    pub fn grid_rect(&self, index: usize, scroll: f32) -> R4 {
        let pad = 12.0 * self.d;
        let gap = 8.0 * self.d;
        let col = index % self.grid_cols;
        let row = index / self.grid_cols;
        let x = self.content.0 + pad + col as f32 * (self.grid_cell_w + gap);
        let y = self.content.1 + pad + row as f32 * (self.grid_cell_h + gap) - scroll;
        (x, y, self.grid_cell_w, self.grid_cell_h)
    }

    pub fn list_content_height(&self, count: usize) -> f32 {
        count as f32 * self.row_h + 16.0 * self.d
    }

    pub fn grid_content_height(&self, count: usize) -> f32 {
        let rows = count.div_ceil(self.grid_cols);
        let pad = 12.0 * self.d;
        let gap = 8.0 * self.d;
        pad * 2.0 + rows as f32 * self.grid_cell_h + rows.saturating_sub(1) as f32 * gap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portrait_hides_sidebar_landscape_pins_it() {
        let ins = Insets { top: 48.0, bottom: 32.0, left: 0.0, right: 0.0 };
        let phone = LayoutMetrics::compute(1080.0, 2400.0, 3.0, ins, true, true, false, false, true);
        assert!(!phone.pinned_sidebar);
        assert_eq!(phone.main_x, 0.0);
        assert_eq!(phone.main_w, 1080.0);

        let tablet = LayoutMetrics::compute(2560.0, 1440.0, 2.25, ins, true, true, false, false, true);
        assert!(tablet.pinned_sidebar);
        assert!(tablet.main_x > 400.0);
        assert!(tablet.grid_cols >= 4);
    }
}
