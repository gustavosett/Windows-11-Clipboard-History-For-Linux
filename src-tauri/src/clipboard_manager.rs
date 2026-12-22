//! Clipboard Manager Module
//! Handles clipboard monitoring, history storage, and paste injection

use arboard::{Clipboard, ImageData};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use chrono::{DateTime, Utc};
use image::{DynamicImage, ImageFormat};
use serde::{Deserialize, Serialize};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

// --- Constants ---

pub const DEFAULT_MAX_HISTORY_SIZE: usize = 50;
const PREVIEW_TEXT_MAX_LEN: usize = 100;
const GIF_CACHE_MARKER: &str = "win11-clipboard-history/gifs/";
const FILE_URI_PREFIX: &str = "file://";
const CLIPBOARD_HELPER_READY_TIMEOUT: Duration = Duration::from_secs(2);
const CLIPBOARD_HELPER_POLL_INTERVAL: Duration = Duration::from_millis(2);

// --- Helper Functions ---

// Simple FNV-1a implementation for stable hashing across restarts
// This avoids the randomization of DefaultHasher which causes duplicates on restart
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

struct FnvHasher(u64);

impl Default for FnvHasher {
    fn default() -> Self {
        FnvHasher(FNV_OFFSET_BASIS)
    }
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= byte as u64;
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }
}

/// Calculates a stable hash for any hashable data.
pub fn calculate_hash<T: Hash>(t: &T) -> u64 {
    let mut s = FnvHasher::default();
    t.hash(&mut s);
    s.finish()
}

/// Helper to get a fresh clipboard instance.
fn get_system_clipboard() -> Result<Clipboard, String> {
    Clipboard::new().map_err(|e| e.to_string())
}

// --- Data Structures ---

/// Content type for clipboard items
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "data")]
pub enum ClipboardContent {
    /// Plain text content
    Text(String),
    /// Rich text with HTML formatting (plain text + optional HTML)
    RichText { plain: String, html: String },
    /// Image as base64 encoded PNG
    Image {
        base64: String,
        width: u32,
        height: u32,
    },
}

impl ClipboardContent {
    /// Publishes this content through the application's own focused window.
    /// Returns `false` when it was not written and a regular clipboard writer
    /// must be used instead.
    pub fn publish_while_focused(&self) -> bool {
        match self {
            ClipboardContent::Text(text) => crate::own_selection::set_text_while_focused(text),
            ClipboardContent::RichText { plain, html } => {
                crate::own_selection::set_html_while_focused(html, plain)
            }
            ClipboardContent::Image { base64, .. } => match BASE64.decode(base64) {
                Ok(png) => crate::own_selection::set_png_while_focused(png),
                Err(_) => false,
            },
        }
    }
}

/// A single clipboard history item
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardItem {
    /// Unique identifier
    pub id: String,
    /// The content
    pub content: ClipboardContent,
    /// When it was copied
    pub timestamp: DateTime<Utc>,
    /// Whether this item is pinned
    pub pinned: bool,
    /// Preview text (for display)
    pub preview: String,
}

impl ClipboardItem {
    pub fn new_text(text: String) -> Self {
        let preview = if text.chars().count() > PREVIEW_TEXT_MAX_LEN {
            format!(
                "{}...",
                text.chars().take(PREVIEW_TEXT_MAX_LEN).collect::<String>()
            )
        } else {
            text.clone()
        };

        Self::create(ClipboardContent::Text(text), preview)
    }

    pub fn new_rich_text(plain: String, html: String) -> Self {
        let preview = if plain.chars().count() > PREVIEW_TEXT_MAX_LEN {
            format!(
                "{}...",
                plain.chars().take(PREVIEW_TEXT_MAX_LEN).collect::<String>()
            )
        } else {
            plain.clone()
        };

        Self::create(ClipboardContent::RichText { plain, html }, preview)
    }

    pub fn new_image(base64: String, width: u32, height: u32, hash: u64) -> Self {
        // We store the hash in the preview string to persist it across sessions
        // without breaking the serialization schema of existing data.
        let preview = format!("Image ({}x{}) #{}", width, height, hash);

        Self::create(
            ClipboardContent::Image {
                base64,
                width,
                height,
            },
            preview,
        )
    }

    fn create(content: ClipboardContent, preview: String) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            content,
            timestamp: Utc::now(),
            pinned: false,
            preview,
        }
    }

    /// Attempts to extract the image hash from the preview string.
    /// Returns None if content is not an image or hash is missing.
    pub fn extract_image_hash(&self) -> Option<u64> {
        if !matches!(self.content, ClipboardContent::Image { .. }) {
            return None;
        }
        self.preview
            .split('#')
            .nth(1)
            .and_then(|h| h.parse::<u64>().ok())
    }
}

// --- Manager Logic ---

/// Snapshot of the markers that keep our own pastes out of the history. A
/// paste abandoned before anything reached the clipboard puts them back, so a
/// later copy of the same content is not dropped as an echo of that paste.
#[derive(Debug, Clone)]
pub struct PasteMarkers {
    text: Option<String>,
    image_hash: Option<u64>,
    added_text_hash: Option<u64>,
}

/// Manages clipboard operations and history
pub struct ClipboardManager {
    history: Vec<ClipboardItem>,
    /// Track the last pasted content to avoid re-adding it to history
    last_pasted_text: Option<String>,
    last_pasted_image_hash: Option<u64>,
    /// Track last added text hash to prevent duplicates from rapid copies
    last_added_text_hash: Option<u64>,
    /// Path to save the history file
    persistence_path: PathBuf,
    /// Maximum number of history items to keep
    max_history_size: usize,
}

impl ClipboardManager {
    fn clamp_max_history_size(size: usize) -> usize {
        match size {
            0 => DEFAULT_MAX_HISTORY_SIZE,
            1..=100_000 => size,
            _ => 100_000,
        }
    }

    pub fn new(persistence_path: PathBuf, max_history_size: usize) -> Self {
        // Normalize the requested max size and avoid huge allocations
        let max_size = Self::clamp_max_history_size(max_history_size);
        let mut manager = Self {
            history: Vec::with_capacity(max_size),
            last_pasted_text: None,
            last_pasted_image_hash: None,
            last_added_text_hash: None,
            persistence_path,
            max_history_size: max_size,
        };
        manager.load_history();
        manager
    }

    /// Updates the maximum history size and enforces the new limit
    pub fn set_max_history_size(&mut self, new_size: usize) {
        let mut clamped = Self::clamp_max_history_size(new_size);
        // Do not set max less than number of pinned items; we won't delete pins automatically
        let pinned_count = self.history.iter().filter(|i| i.pinned).count();
        if clamped < pinned_count {
            eprintln!(
                "clipboard_manager: requested max history size ({}) is less than the number of pinned items ({}); increasing limit to preserve pinned items.",
                clamped,
                pinned_count
            );
            clamped = pinned_count;
        }
        self.max_history_size = clamped;
        let trimmed = self.enforce_history_limit();
        if trimmed {
            self.save_history();
        }
    }

    /// Gets the current maximum history size
    pub fn get_max_history_size(&self) -> usize {
        self.max_history_size
    }

    fn load_history(&mut self) {
        if !self.persistence_path.exists() {
            return;
        }

        match fs::read_to_string(&self.persistence_path) {
            Ok(content) => {
                match serde_json::from_str::<Vec<ClipboardItem>>(&content) {
                    Ok(items) => {
                        // Reorder items so pinned come first while preserving order within each group
                        let mut pinned_items = Vec::new();
                        let mut unpinned_items = Vec::new();

                        for item in items {
                            if item.pinned {
                                pinned_items.push(item);
                            } else {
                                unpinned_items.push(item);
                            }
                        }

                        pinned_items.extend(unpinned_items);
                        self.history = pinned_items;
                        // Ensure loaded history respects configured limit immediately
                        let history_trimmed = self.enforce_history_limit();
                        // If the loaded history was trimmed, persist it so disk stays in sync.
                        // Avoid saving when nothing changed.
                        if history_trimmed {
                            self.save_history();
                        }
                        // Initialize last_added_text_hash from the most recent item (even if pinned)
                        // This prevents duplication on startup if the clipboard content matches the top item
                        if let Some(first) = self.history.first() {
                            match &first.content {
                                ClipboardContent::Text(text) => {
                                    self.last_added_text_hash = Some(calculate_hash(text));
                                }
                                ClipboardContent::RichText { plain, .. } => {
                                    self.last_added_text_hash = Some(calculate_hash(plain));
                                }
                                ClipboardContent::Image { .. } => {
                                    if let Some(_hash) = first.extract_image_hash() {
                                        // We don't have a separate last_added_image_hash,
                                        // but we can at least avoid text hash collision
                                        self.last_added_text_hash = None;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => eprintln!("Failed to parse history: {}", e),
                }
            }
            Err(e) => eprintln!("Failed to read history file: {}", e),
        }
    }

    pub fn save_history(&self) {
        match serde_json::to_string_pretty(&self.history) {
            Ok(content) => {
                if let Some(parent) = self.persistence_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Err(e) = fs::write(&self.persistence_path, content) {
                    eprintln!("Failed to save history: {}", e);
                }
            }
            Err(e) => eprintln!("Failed to serialize history: {}", e),
        }
    }

    // --- Monitoring / Reading ---

    pub fn get_current_text(&mut self) -> Result<String, arboard::Error> {
        // We unwrap internal map error because arboard::Error is the expected return type here
        // for the monitoring loop in main.rs
        Clipboard::new()?.get_text()
    }

    /// Try to get HTML content from clipboard. Returns None if not available.
    pub fn get_current_html(&self) -> Option<String> {
        let mut clipboard = get_system_clipboard().ok()?;
        clipboard.get().html().ok()
    }

    pub fn get_current_image(
        &mut self,
    ) -> Result<Option<(ImageData<'static>, u64)>, arboard::Error> {
        let mut clipboard = Clipboard::new()?;

        match clipboard.get_image() {
            Ok(image) => {
                let hash = calculate_hash(&image.bytes);
                let owned = ImageData {
                    width: image.width,
                    height: image.height,
                    bytes: image.bytes.into_owned().into(),
                };
                Ok(Some((owned, hash)))
            }
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(e),
        }
    }

    // --- Adding Items ---

    /// Add text content to history, with optional HTML for rich text
    pub fn add_text(&mut self, text: String, html: Option<String>) -> Option<ClipboardItem> {
        if self.should_skip_text(&text) {
            return None;
        }

        let text_hash = calculate_hash(&text);

        // Rapid copy detection
        if Some(text_hash) == self.last_added_text_hash {
            return None;
        }

        // Check if this exact text is already the most recent non-pinned item
        // If so, skip entirely - no need to add or move
        if self.is_duplicate_text(&text) {
            self.last_added_text_hash = Some(text_hash);
            return None;
        }

        // Check if this text exists elsewhere in history (not at top)
        // If so, remove the old entry so we can add fresh at top
        self.remove_duplicate_text_from_history(&text);

        // Create new item - use RichText if HTML is available, otherwise plain Text
        let item = match html {
            Some(html_content) if !html_content.trim().is_empty() => {
                ClipboardItem::new_rich_text(text, html_content)
            }
            _ => ClipboardItem::new_text(text),
        };
        self.insert_item(item.clone());

        self.last_added_text_hash = Some(text_hash);

        Some(item)
    }

    pub fn add_image(&mut self, image_data: ImageData<'_>, hash: u64) -> Option<ClipboardItem> {
        if self.should_skip_image(hash) {
            return None;
        }

        let base64_image = self.convert_image_to_base64(&image_data)?;

        let item = ClipboardItem::new_image(
            base64_image,
            image_data.width as u32,
            image_data.height as u32,
            hash,
        );

        self.insert_item(item.clone());
        Some(item)
    }

    // --- State Management Helpers ---

    fn should_skip_text(&mut self, text: &str) -> bool {
        if text.trim().is_empty() {
            return true;
        }

        // Skip internal GIF cache URIs
        if text.contains(FILE_URI_PREFIX) && text.contains(GIF_CACHE_MARKER) {
            eprintln!("[ClipboardManager] Skipping GIF cache URI");
            return true;
        }

        // Skip self-pasted content
        if let Some(ref pasted) = self.last_pasted_text {
            if pasted == text {
                self.last_pasted_text = None;
                return true;
            }
            // Clipboard has changed to something else; the paste echo window has passed.
            self.last_pasted_text = None;
        }

        false
    }

    fn should_skip_image(&mut self, hash: u64) -> bool {
        // Check if just pasted
        if let Some(pasted_hash) = self.last_pasted_image_hash {
            if pasted_hash == hash {
                self.last_pasted_image_hash = None;
                return true;
            }
        }

        // Check if it's the exact same image as the most recent non-pinned item
        if let Some(item) = self.history.iter().find(|item| !item.pinned) {
            if let Some(item_hash) = item.extract_image_hash() {
                if item_hash == hash {
                    return true;
                }
            }
        }

        false
    }

    fn is_duplicate_text(&self, text: &str) -> bool {
        // Check only the very first non-pinned item for exact match logic
        // used in rapid detection
        if let Some(item) = self.history.iter().find(|item| !item.pinned) {
            match &item.content {
                ClipboardContent::Text(t) if t == text => return true,
                ClipboardContent::RichText { plain, .. } if plain == text => return true,
                _ => {}
            }
        }
        false
    }

    fn remove_duplicate_text_from_history(&mut self, text: &str) {
        if let Some(pos) = self.history.iter().position(|item| {
            if item.pinned {
                return false;
            }
            match &item.content {
                ClipboardContent::Text(t) => t == text,
                ClipboardContent::RichText { plain, .. } => plain == text,
                _ => false,
            }
        }) {
            self.history.remove(pos);
        }
    }

    fn convert_image_to_base64(&self, image_data: &ImageData<'_>) -> Option<String> {
        let img = DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(
                image_data.width as u32,
                image_data.height as u32,
                image_data.bytes.to_vec(),
            )?, // Returns None if dimensions don't match bytes
        );

        let mut buffer = Cursor::new(Vec::new());
        img.write_to(&mut buffer, ImageFormat::Png).ok()?;
        Some(BASE64.encode(buffer.get_ref()))
    }

    fn insert_item(&mut self, item: ClipboardItem) {
        // Insert after pinned items (first non-pinned slot)
        // If all items are pinned, insert at the end to preserve pinned ordering
        let insert_pos = self
            .history
            .iter()
            .position(|i| !i.pinned)
            .unwrap_or(self.history.len());
        self.history.insert(insert_pos, item);

        // Trim history
        self.enforce_history_limit();
        self.save_history();
    }

    /// Enforce the configured history size. Returns true if trimming occurred.
    fn enforce_history_limit(&mut self) -> bool {
        let before = self.history.len();
        while self.history.len() > self.max_history_size {
            // Remove from the end, skipping pinned items if possible
            if let Some(pos) = self.history.iter().rposition(|i| !i.pinned) {
                self.history.remove(pos);
            } else {
                // All items are pinned. We stopped removing to avoid deleting pins.
                break;
            }
        }
        self.history.len() != before
    }

    // --- Accessors ---

    pub fn get_history(&self) -> Vec<ClipboardItem> {
        self.history.clone()
    }

    pub fn get_item(&self, id: &str) -> Option<&ClipboardItem> {
        self.history.iter().find(|item| item.id == id)
    }

    pub fn clear(&mut self) {
        self.history.retain(|item| item.pinned);
        self.save_history();
    }

    pub fn remove_item(&mut self, id: &str) {
        self.history.retain(|item| item.id != id);
        self.save_history();
    }

    pub fn toggle_pin(&mut self, id: &str) -> Option<ClipboardItem> {
        // Find the item and toggle its pin status
        let pos = self.history.iter().position(|i| i.id == id)?;
        self.history[pos].pinned = !self.history[pos].pinned;

        // Reposition the item so the invariant
        let item = self.history.remove(pos);
        let insert_pos = self
            .history
            .iter()
            .position(|i| !i.pinned)
            .unwrap_or(self.history.len());
        self.history.insert(insert_pos, item);

        let item_clone = self.history[insert_pos].clone();
        self.save_history();
        Some(item_clone)
    }

    /// Move an item to the top of the history (respecting pinned items)
    /// If the item is pinned, it moves to the top of pinned items
    /// If not pinned, it moves to the first non-pinned position
    pub fn move_item_to_top(&mut self, id: &str) -> bool {
        // Find the item's current position
        let current_pos = match self.history.iter().position(|i| i.id == id) {
            Some(pos) => pos,
            None => return false, // Item not found
        };
        // Determine where we *would* insert based on pinned status, without mutating yet
        let item_pinned = self.history[current_pos].pinned;
        let insert_pos = if item_pinned {
            // Move to top of pinned items (position 0)
            0
        } else {
            // Move to first non-pinned position (right after all pinned items)
            self.history
                .iter()
                .position(|i| !i.pinned)
                .unwrap_or(self.history.len())
        };
        // If the item is already at the correct position, avoid unnecessary mutation and I/O
        if insert_pos == current_pos {
            return true;
        }
        // Now actually move the item
        let item = self.history.remove(current_pos);
        self.history.insert(insert_pos, item);
        self.save_history();
        true
    }

    pub fn cleanup_old_items(&mut self, interval_minutes: u64) -> bool {
        if interval_minutes == 0 {
            return false;
        }

        let now = Utc::now();
        let mut changed = false;

        // Use a more robust time comparison
        self.history.retain(|item| {
            if item.pinned {
                return true;
            }

            let age_seconds = now.signed_duration_since(item.timestamp).num_seconds();
            let interval_seconds = (interval_minutes * 60) as i64;
            let keep = age_seconds < interval_seconds;

            if !keep {
                changed = true;
                println!(
                    "[ClipboardManager] Auto-deleting old item: {} (age: {}s, limit: {}s)",
                    item.id, age_seconds, interval_seconds
                );
            }
            keep
        });

        if changed {
            self.save_history();
        }

        changed
    }

    // --- Paste Logic ---

    pub fn mark_as_pasted(&mut self, item: &ClipboardItem) {
        match &item.content {
            ClipboardContent::Text(text) => {
                self.last_pasted_text = Some(text.clone());
                self.last_pasted_image_hash = None;
            }
            ClipboardContent::RichText { plain, html: _ } => {
                self.last_pasted_text = Some(plain.clone());
                self.last_pasted_image_hash = None;
            }
            ClipboardContent::Image { .. } => {
                if let Some(hash) = item.extract_image_hash() {
                    self.last_pasted_image_hash = Some(hash);
                }
                self.last_pasted_text = None;
            }
        }
    }

    /// Mark a specific text as pasted (to prevent it from appearing in history)
    /// Used for emojis/special insertions
    pub fn mark_text_as_pasted(&mut self, text: &str) {
        self.last_pasted_text = Some(text.to_string());
        self.last_added_text_hash = Some(calculate_hash(&text));
    }

    pub fn paste_markers(&self) -> PasteMarkers {
        PasteMarkers {
            text: self.last_pasted_text.clone(),
            image_hash: self.last_pasted_image_hash,
            added_text_hash: self.last_added_text_hash,
        }
    }

    pub fn restore_paste_markers(&mut self, markers: PasteMarkers) {
        self.last_pasted_text = markers.text;
        self.last_pasted_image_hash = markers.image_hash;
        self.last_added_text_hash = markers.added_text_hash;
    }

    pub fn paste_item(&mut self, item: &ClipboardItem) -> Result<(), String> {
        self.paste_item_with_clipboard_state(item, false)
    }

    /// Pastes `item`. `clipboard_ready` tells that the caller already
    /// published the item's content as the clipboard selection, so only the
    /// keystroke is left to do.
    pub fn paste_item_with_clipboard_state(
        &mut self,
        item: &ClipboardItem,
        clipboard_ready: bool,
    ) -> Result<(), String> {
        // 1. Prevent loop: Mark as pasted before OS action
        self.mark_as_pasted(item);

        if clipboard_ready {
            self.simulate_paste_action()?;
            self.move_item_to_top(&item.id);
            return Ok(());
        }

        // 2. Write content to OS clipboard
        match &item.content {
            ClipboardContent::Text(text) => {
                self.set_text_robust(text)?;
            }
            ClipboardContent::RichText { plain, html } => {
                // Set HTML with plain text as fallback - this preserves formatting
                self.set_html_robust(html, plain)?;
            }
            ClipboardContent::Image {
                base64,
                width,
                height,
            } => {
                self.set_image_robust(base64, *width, *height)?;
            }
        }

        // 3. Simulate User Input
        self.simulate_paste_action()?;

        // 4. Move item to top of history so it's easily accessible for repeated use
        self.move_item_to_top(&item.id);

        Ok(())
    }

    fn set_image_robust(&self, base64_str: &str, width: u32, height: u32) -> Result<(), String> {
        let bytes = BASE64
            .decode(base64_str)
            .map_err(|e| format!("Base64 decode failed: {}", e))?;

        #[cfg(target_os = "linux")]
        {
            if crate::session::is_wayland() {
                if self
                    .set_clipboard_external("wl-copy", &["--type", "image/png"], &bytes)
                    .is_ok()
                {
                    return Ok(());
                }
            } else if self
                .set_clipboard_external(
                    "xclip",
                    &["-selection", "clipboard", "-t", "image/png"],
                    &bytes,
                )
                .is_ok()
            {
                return Ok(());
            }
        }

        let mut clipboard = get_system_clipboard()?;
        let img =
            image::load_from_memory(&bytes).map_err(|e| format!("Image load failed: {}", e))?;
        let rgba = img.to_rgba8();
        let expected_bytes = rgba.into_raw();

        let image_data = ImageData {
            width: width as usize,
            height: height as usize,
            bytes: expected_bytes.clone().into(),
        };

        clipboard.set_image(image_data).map_err(|e| e.to_string())?;

        // Reading through the same arboard instance performs the backend
        // round trip that confirms our provider owns and serves the selection.
        let observed = clipboard.get_image().map_err(|e| e.to_string())?;
        if observed.width != width as usize
            || observed.height != height as usize
            || observed.bytes.as_ref() != expected_bytes.as_slice()
        {
            return Err("Clipboard image verification returned different data".to_string());
        }

        Ok(())
    }

    fn simulate_paste_action(&self) -> Result<(), String> {
        // Clipboard writers return only after their platform-specific
        // readiness barrier. The serving process (or arboard's verified global
        // worker) outlives this call, so no fixed post-paste retention is needed.
        crate::input_simulator::simulate_paste_keystroke()
    }

    /// Robustly set text to clipboard using xclip/wl-copy on Linux if available,
    /// falling back to arboard. This fixes issues on distros like Kali Linux.
    pub fn set_text_robust(&self, text: &str) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            if crate::session::is_wayland() {
                if let Ok(()) = self.set_clipboard_external(
                    "wl-copy",
                    &["--type", "text/plain;charset=utf-8"],
                    text.as_bytes(),
                ) {
                    return Ok(());
                }
            } else if let Ok(()) = self.set_clipboard_external(
                "xclip",
                &["-selection", "clipboard", "-t", "UTF8_STRING"],
                text.as_bytes(),
            ) {
                return Ok(());
            }
        }

        // Fallback to arboard
        let mut clipboard = get_system_clipboard()?;
        clipboard.set_text(text).map_err(|e| e.to_string())?;
        let observed = clipboard.get_text().map_err(|e| e.to_string())?;
        if observed != text {
            return Err("Clipboard text verification returned different data".to_string());
        }
        Ok(())
    }

    /// Robustly set HTML to clipboard using xclip/wl-copy on Linux if available,
    /// falling back to arboard.
    pub fn set_html_robust(&self, html: &str, plain: &str) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            if crate::session::is_wayland() {
                if let Ok(()) = self.set_clipboard_external(
                    "wl-copy",
                    &["--type", "text/html"],
                    html.as_bytes(),
                ) {
                    let _ = self.set_text_robust(plain);
                    return Ok(());
                }
            } else if let Ok(()) = self.set_clipboard_external(
                "xclip",
                &["-selection", "clipboard", "-t", "text/html"],
                html.as_bytes(),
            ) {
                let _ = self.set_text_robust(plain);
                return Ok(());
            }
        }

        // Fallback to arboard (which handles multiple MIME types correctly)
        let mut clipboard = get_system_clipboard()?;
        clipboard
            .set_html(html, Some(plain))
            .map_err(|e| e.to_string())?;
        let observed = clipboard.get().html().map_err(|e| e.to_string())?;
        if observed != html {
            return Err("Clipboard HTML verification returned different data".to_string());
        }
        Ok(())
    }

    fn set_clipboard_external(&self, cmd: &str, args: &[&str], data: &[u8]) -> Result<(), String> {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};

        // Snapshot the current selection owner so we can detect the handoff.
        let owner_before = crate::paste_sync::clipboard_owner();

        let mut child = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to spawn {}: {}", cmd, e))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(data)
                .map_err(|e| format!("Pipe write error: {}", e))?;
        }

        if cmd == "wl-copy" {
            // wl-copy's foreground parent exits only after the Wayland
            // selection was installed. Waiting for that exit is an adaptive
            // readiness acknowledgement: immediate on a fast compositor and
            // longer only while a constrained compositor is still working.
            return wait_for_clipboard_helper_ready(&mut child, cmd);
        }

        // On X11, selection ownership is directly observable. A timeout is a
        // failed precondition, not permission to emit an unverified Ctrl+V.
        let handoff_confirmed = crate::paste_sync::settle_clipboard_handoff(
            owner_before,
            CLIPBOARD_HELPER_READY_TIMEOUT,
        );
        if !handoff_confirmed {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "{} did not acquire the clipboard selection within {:?}",
                cmd, CLIPBOARD_HELPER_READY_TIMEOUT
            ));
        }

        match child.try_wait() {
            Ok(Some(status)) if !status.success() => {
                let mut stderr = String::new();
                if let Some(mut stderr_pipe) = child.stderr.take() {
                    let _ = stderr_pipe.read_to_string(&mut stderr);
                }
                Err(format!(
                    "{} exited with status {}. Stderr: {}",
                    cmd,
                    status,
                    stderr.trim()
                ))
            }
            Ok(_) => {
                // xclip remains alive to serve selection requests. Reap it in
                // the background after another application takes ownership.
                thread::spawn(move || {
                    let _ = child.wait();
                });
                Ok(())
            }
            Err(e) => Err(format!("Process status check failed: {}", e)),
        }
    }
}

/// Waits for helpers such as wl-copy whose parent process exits after the
/// clipboard selection is ready. The child serving the selection has already
/// forked by then, so waiting for the parent does not shorten clipboard life.
fn wait_for_clipboard_helper_ready(
    child: &mut std::process::Child,
    command: &str,
) -> Result<(), String> {
    use std::io::Read;

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                return Err(format!(
                    "{} exited with status {}. Stderr: {}",
                    command,
                    status,
                    stderr.trim()
                ));
            }
            Ok(None) if start.elapsed() < CLIPBOARD_HELPER_READY_TIMEOUT => {
                thread::sleep(CLIPBOARD_HELPER_POLL_INTERVAL);
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{} did not confirm clipboard readiness within {:?}",
                    command, CLIPBOARD_HELPER_READY_TIMEOUT
                ));
            }
            Err(error) => {
                return Err(format!("Failed to inspect {} status: {}", command, error));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(name: &str) -> ClipboardManager {
        let path = std::env::temp_dir().join(format!(
            "clipboard-history-test-{}-{}.json",
            name,
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        ClipboardManager::new(path, 10)
    }

    #[test]
    fn pasted_text_echo_is_not_added_to_history() {
        let mut manager = manager("echo");
        manager.mark_text_as_pasted("hello");
        assert!(manager.add_text("hello".to_string(), None).is_none());
    }

    #[test]
    fn restored_markers_let_a_later_copy_of_the_same_text_in() {
        let mut manager = manager("restored");
        let markers = manager.paste_markers();
        manager.mark_text_as_pasted("hello");
        manager.restore_paste_markers(markers);
        assert!(manager.add_text("hello".to_string(), None).is_some());
    }
}
