//! Displays. On macOS this wraps CoreGraphics; here it is a stub until display
//! capture lands (Windows.Graphics.Capture).

/// Ids of the connected displays.
pub fn active_displays() -> Vec<u32> {
    Vec::new()
}

/// Stable id of a display across reconnects.
pub fn display_uuid(_id: u32) -> String {
    String::new()
}
