//! Centralized virtual device/OS profile: the single source of
//! truth for guest device identity, OS identity, screen geometry,
//! orientation, traits and safe-area insets. Independent of the
//! translator backends and of the host platform/window system;
//! host windows derive their viewport from this profile (aspect
//! ratio preserved, guest point coordinates scaled to host
//! pixels) regardless of host DPI or window zoom.
//!
//! Reported identity (product/OS strings, identifiers, geometry)
//! is distinguished from implemented capabilities: the profile
//! only *describes* the virtual device; which guest APIs are
//! actually implemented lives in `loader.rs`/`translator`.

/// Device orientation (bounds swap between portrait/landscape).
#[allow(dead_code)] // landscape variants exercised by tests/future profiles
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Portrait,
    LandscapeLeft,
    LandscapeRight,
}

impl Orientation {
    /// `UIDeviceOrientation` values (portrait = 1, landscapeLeft = 4,
    /// landscapeRight = 3).
    pub fn ui_device_value(self) -> u64 {
        match self {
            Orientation::Portrait => 1,
            Orientation::LandscapeLeft => 4,
            Orientation::LandscapeRight => 3,
        }
    }

    pub fn is_landscape(self) -> bool {
        !matches!(self, Orientation::Portrait)
    }
}

/// Virtual device + OS description.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceProfile {
    /// Marketing name, e.g. "iPhone 18 Pro Max".
    pub product_name: String,
    /// `hw.model` product identifier, e.g. "iPhone19,7".
    pub product_identifier: String,
    /// UIDevice `model`/`localizedModel` family string.
    pub device_family: String,
    /// UIDevice `name` (default user-visible device name).
    pub device_name: String,
    /// CPU architecture reported by `hw.machine`.
    pub cpu_arch: String,
    /// OS name (`systemName`), e.g. "iOS".
    pub os_name: String,
    /// OS version (major, minor, patch), e.g. (27, 2, 0).
    pub os_version: (u64, u64, u64),
    /// OS build number, e.g. "24B119" (`kern.osversion`).
    pub os_build: String,
    /// Logical screen size in points, portrait (width, height).
    pub logical_points: (f64, f64),
    /// Native screen resolution in pixels, portrait (width, height).
    pub native_pixels: (u32, u32),
    /// Display scale factor (points -> pixels), e.g. 3.0.
    pub scale: f64,
    /// Maximum refresh rate in Hz (ProMotion), e.g. 120.
    pub max_refresh_hz: u64,
    /// Guest-visible page size in bytes (16 KiB on A17-and-later
    /// iPhones). The loader's internal permission bitmap keeps a
    /// finer 4 KiB granularity; all guest-visible page rounding,
    /// alignment validation and page-size reporting use this.
    pub page_size: u64,
    /// Safe-area insets in points as (top, left, bottom, right)
    /// for portrait and landscape (see `safe_area_insets`).
    pub safe_insets_portrait: (f64, f64, f64, f64),
    pub safe_insets_landscape: (f64, f64, f64, f64),
    pub orientation: Orientation,
}

impl DeviceProfile {
    /// Default profile: iPhone 18 Pro Max (identifier iPhone19,7,
    /// the C2-modem global variant) on iOS 27.2 (build 24B119).
    /// Display: 2868x1320 pixels at 460 ppi, 440x956 points at
    /// scale 3.0, ProMotion up to 120 Hz (Apple tech specs).
    pub fn iphone_18_pro_max() -> Self {
        DeviceProfile {
            product_name: "iPhone 18 Pro Max".to_string(),
            product_identifier: "iPhone19,7".to_string(),
            device_family: "iPhone".to_string(),
            device_name: "iPhone".to_string(),
            cpu_arch: "arm64".to_string(),
            os_name: "iOS".to_string(),
            os_version: (27, 2, 0),
            os_build: "24B119".to_string(),
            logical_points: (440.0, 956.0),
            native_pixels: (1320, 2868),
            scale: 3.0,
            max_refresh_hz: 120,
            page_size: 16384,
            // Dynamic Island devices: 59pt top (status bar +
            // island), 34pt bottom (home indicator) in portrait;
            // 59pt left/right and 21pt bottom in landscape.
            safe_insets_portrait: (59.0, 0.0, 34.0, 0.0),
            safe_insets_landscape: (0.0, 59.0, 21.0, 59.0),
            orientation: Orientation::Portrait,
        }
    }

    /// Profile by CLI name. Only the default device is currently
    /// shipped; unknown names are rejected by the caller.
    pub fn by_name(name: &str) -> Option<Self> {
        match name {
            "iphone18promax" => Some(Self::iphone_18_pro_max()),
            _ => None,
        }
    }

    /// OS version string, e.g. "27.2".
    pub fn os_version_string(&self) -> String {
        let (major, minor, patch) = self.os_version;
        if patch != 0 {
            format!("{major}.{minor}.{patch}")
        } else {
            format!("{major}.{minor}")
        }
    }

    /// `__availability_version_check` packed version
    /// (major<<16 | minor<<8 | patch).
    pub fn os_version_packed(&self) -> u64 {
        let (major, minor, patch) = self.os_version;
        (major << 16) | (minor << 8) | patch
    }

    /// Screen bounds in points for the current orientation
    /// (UIScreen.bounds semantics: orientation-aware).
    pub fn bounds_points(&self) -> (f64, f64, f64, f64) {
        let (w, h) = self.logical_points;
        if self.orientation.is_landscape() {
            (0.0, 0.0, h, w)
        } else {
            (0.0, 0.0, w, h)
        }
    }

    /// Native screen bounds in pixels for the current orientation
    /// (UIScreen.nativeBounds semantics).
    pub fn native_bounds_pixels(&self) -> (u32, u32, u32, u32) {
        let (w, h) = self.native_pixels;
        if self.orientation.is_landscape() {
            (0, 0, h, w)
        } else {
            (0, 0, w, h)
        }
    }

    /// Safe-area insets (top, left, bottom, right) in points for
    /// the current orientation.
    pub fn safe_area_insets(&self) -> (f64, f64, f64, f64) {
        if self.orientation.is_landscape() {
            self.safe_insets_landscape
        } else {
            self.safe_insets_portrait
        }
    }

    /// Host client size (pixels) that fits the guest logical
    /// aspect ratio inside `avail_w`x`avail_h` with the given
    /// margin fraction (0.9 = use 90% of available). Preserves
    /// the portrait aspect announced by the profile regardless
    /// of host DPI.
    pub fn initial_client_size(&self, avail_w: u32, avail_h: u32) -> (u32, u32) {
        let (pw, ph) = self.logical_points;
        let scale = (avail_w as f64 * 0.9 / pw).min(avail_h as f64 * 0.9 / ph);
        let scale = scale.clamp(0.25, 1.5);
        (
            ((pw * scale).round() as u32).max(1),
            ((ph * scale).round() as u32).max(1),
        )
    }

    /// Guest-points -> host-pixels transform for a client rect of
    /// `client_w`x`client_h` host pixels: uniform scale fitting
    /// the logical rect inside the client rect, centered
    /// (letterboxed). Returns (scale, offset_x, offset_y).
    pub fn host_transform(&self, client_w: f64, client_h: f64) -> (f64, f64, f64) {
        let (pw, ph) = self.logical_points;
        if client_w <= 0.0 || client_h <= 0.0 || pw <= 0.0 || ph <= 0.0 {
            return (1.0, 0.0, 0.0);
        }
        let scale = (client_w / pw).min(client_h / ph);
        (
            scale,
            (client_w - pw * scale) / 2.0,
            (client_h - ph * scale) / 2.0,
        )
    }
}

impl Default for DeviceProfile {
    fn default() -> Self {
        Self::iphone_18_pro_max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_values() {
        let p = DeviceProfile::iphone_18_pro_max();
        assert_eq!(p.product_identifier, "iPhone19,7");
        assert_eq!(p.logical_points, (440.0, 956.0));
        assert_eq!(p.native_pixels, (1320, 2868));
        assert_eq!(p.scale, 3.0);
        // Native pixels are exactly points * scale.
        assert_eq!(p.native_pixels.0 as f64, p.logical_points.0 * p.scale);
        assert_eq!(p.native_pixels.1 as f64, p.logical_points.1 * p.scale);
        assert_eq!(p.max_refresh_hz, 120);
        assert_eq!(p.os_version, (27, 2, 0));
        assert_eq!(p.os_build, "24B119");
        assert_eq!(p.os_version_string(), "27.2");
        assert_eq!(p.os_version_packed(), (27 << 16) | (2 << 8));
        assert_eq!(p.bounds_points(), (0.0, 0.0, 440.0, 956.0));
        assert_eq!(p.native_bounds_pixels(), (0, 0, 1320, 2868));
        assert_eq!(p.safe_area_insets(), (59.0, 0.0, 34.0, 0.0));
    }

    #[test]
    fn landscape_swaps_bounds() {
        let mut p = DeviceProfile::iphone_18_pro_max();
        p.orientation = Orientation::LandscapeLeft;
        assert_eq!(p.bounds_points(), (0.0, 0.0, 956.0, 440.0));
        assert_eq!(p.native_bounds_pixels(), (0, 0, 2868, 1320));
        assert_eq!(p.safe_area_insets(), (0.0, 59.0, 21.0, 59.0));
        assert_eq!(p.orientation.ui_device_value(), 4);
    }

    #[test]
    fn viewport_preserves_aspect() {
        let p = DeviceProfile::iphone_18_pro_max();
        let (w, h) = p.initial_client_size(1920, 1080);
        let aspect = w as f64 / h as f64;
        let expected = 440.0 / 956.0;
        assert!((aspect - expected).abs() < 0.01, "{aspect} vs {expected}");
        assert!(w <= 1920 && h <= 1080);
        // Transform centers the logical rect inside the client.
        let (scale, ox, oy) = p.host_transform(w as f64, h as f64);
        assert!((440.0 * scale - w as f64).abs() < 1.0);
        assert!((956.0 * scale - h as f64).abs() < 1.0);
        assert!(ox >= 0.0 && oy >= 0.0);
    }

    #[test]
    fn by_name_rejects_unknown() {
        assert!(DeviceProfile::by_name("iphone18promax").is_some());
        assert!(DeviceProfile::by_name("iphone15").is_none());
    }
}
