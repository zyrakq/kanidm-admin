// app/src/customization/store.rs
//
// Filesystem store for customization overrides. Four image slots
// (logo/favicon, light and dark), each one file named exactly after the
// slot plus a `<slot>.meta` sidecar holding the persisted content type.
// Theme variants are ordinary `.css` files in per-mode subfolders of
// the `themes/` directory (`themes/light/`, `themes/dark/`; separate
// namespaces — the same file name may exist in both). The active
// variant per mode resolves as: stored page selection
// (`selection.json`) → config-set file name (validated against that
// mode's discovered list) → none (built-in default).
// The manifest version is the max mtime across slot files, variant
// files and the selection file (unix seconds) and doubles as the
// frontend cache-buster.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::customization::sanitize::sanitize_svg;

/// Themes subdirectory of the customization dir (implied, not configured).
const THEMES_SUBDIR: &str = "themes";

/// Persisted per-mode page selection, stored as `selection.json`.
const SELECTION_FILE: &str = "selection.json";

/// Maximum number of theme variants kept per mode folder (per-mode
/// quota; the upload API rejects a new variant once the folder is full).
const MAX_VARIANTS_PER_MODE: usize = 50;

/// The 8-byte PNG file signature required for `image/png` uploads.
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Process-wide counter making every temp file name unique across
/// concurrent writers and threads (pid + counter + name).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The four overrideable image slots (logo/favicon, light and dark).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Slot {
    LogoLight,
    LogoDark,
    FaviconLight,
    FaviconDark,
}

impl Slot {
    pub const ALL: [Slot; 4] = [
        Slot::LogoLight,
        Slot::LogoDark,
        Slot::FaviconLight,
        Slot::FaviconDark,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Slot::LogoLight => "logo-light",
            Slot::LogoDark => "logo-dark",
            Slot::FaviconLight => "favicon-light",
            Slot::FaviconDark => "favicon-dark",
        }
    }

    /// Parse a slot name from a URL path segment.
    pub fn parse(name: &str) -> Option<Slot> {
        Slot::ALL.iter().copied().find(|s| s.as_str() == name)
    }
}

/// Allowed image content types (SVG is sanitized at write time).
const IMAGE_TYPES: [&str; 2] = ["image/svg+xml", "image/png"];

/// Theme mode addressed by the selection endpoint and the serve URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeMode {
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 2] = [ThemeMode::Light, ThemeMode::Dark];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }

    /// Parse a mode name ("light" / "dark").
    pub fn parse(name: &str) -> Option<ThemeMode> {
        ThemeMode::ALL.iter().copied().find(|m| m.as_str() == name)
    }
}

/// Stored page selection per mode (`selection.json`). `None` means the
/// config default (or the built-in stylesheet) applies.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeSelection {
    #[serde(default)]
    pub light: Option<String>,
    #[serde(default)]
    pub dark: Option<String>,
}

impl ThemeSelection {
    fn get(&self, mode: ThemeMode) -> Option<String> {
        match mode {
            ThemeMode::Light => self.light.clone(),
            ThemeMode::Dark => self.dark.clone(),
        }
    }

    fn set(&mut self, mode: ThemeMode, name: Option<String>) {
        match mode {
            ThemeMode::Light => self.light = name,
            ThemeMode::Dark => self.dark = name,
        }
    }
}

/// Per-mode theme info for the manifest.
#[derive(Debug, Clone, Serialize)]
pub struct ThemeModeInfo {
    /// Sorted discovered variant file names for this mode's folder
    /// (auto-discovery; each folder is its own namespace).
    pub available: Vec<String>,
    /// Effective variant file name, or `None` for the built-in default.
    pub selected: Option<String>,
    /// Config/env-set deployment default (as configured, even when the
    /// file is missing — `selected` already fell through in that case).
    pub config_selected: Option<String>,
    /// Where `selected` comes from: "selection", "config" or "builtin".
    pub source: &'static str,
}

/// Theme section of the manifest.
#[derive(Debug, Clone, Serialize)]
pub struct ThemeManifest {
    pub light: ThemeModeInfo,
    pub dark: ThemeModeInfo,
}

/// Persisted manifest entry for one image slot.
#[derive(Debug, Clone, Serialize)]
pub struct SlotEntry {
    pub present: bool,
    pub content_type: Option<String>,
    pub updated_at: Option<i64>,
}

/// Full manifest returned by `GET /api/customization`.
#[derive(Debug, Clone, Serialize)]
pub struct Manifest {
    /// Max mtime across slots, variants and the selection file (unix
    /// seconds, "0" when empty) — the frontend cache-buster.
    pub version: String,
    /// All four image slots, always.
    pub slots: Vec<(String, SlotEntry)>,
    /// Theme variants and per-mode resolution.
    pub theme: ThemeManifest,
}

/// Store-level failures, mapped to HTTP responses by the handlers.
#[derive(Debug)]
pub enum StoreError {
    /// Unsupported content type; carries the allowed list so the
    /// handler can render a per-kind message.
    InvalidType {
        content_type: String,
        allowed: Vec<String>,
    },
    /// Upload exceeds `max_size_bytes`.
    TooLarge { size: usize, limit: i64 },
    /// Variant file name failed sanitization.
    InvalidName { name: String, reason: &'static str },
    /// A variant with this name already exists.
    AlreadyExists { name: String },
    /// Selection/deletion names a variant that is not on disk.
    UnknownVariant { name: String },
    /// The SVG sanitizer rejected the upload (malformed XML, DOCTYPE,
    /// disallowed element/attribute structure, ...). Client error (400).
    InvalidSvg { message: String },
    /// The uploaded bytes do not match the declared image type (PNG
    /// magic-byte check). Client error (400).
    InvalidImage { message: String },
    /// The per-mode theme variant quota is full. Client error (400).
    VariantLimit { mode: &'static str, limit: usize },
    /// Filesystem failure (dir creation, write, read, remove).
    Io(io::Error),
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

/// Filesystem-backed customization store.
pub struct CustomizationStore {
    dir: PathBuf,
    max_size_bytes: i64,
    /// Config/env-set deployment defaults (file names, may be empty).
    config_light: String,
    config_dark: String,
    /// Serializes every mutating operation (store / remove / store_variant
    /// / remove_variant / select_variant and the startup migration) so the
    /// existence checks and the writes that follow them cannot race. Reads
    /// take no lock: they only ever observe a complete file because writes
    /// land through rename.
    write_lock: Mutex<()>,
}

impl CustomizationStore {
    /// Build the store and run the legacy-slot startup migration.
    pub fn new(dir: PathBuf, max_size_bytes: i64, config_light: String, config_dark: String) -> Self {
        let store = Self {
            dir,
            max_size_bytes,
            config_light,
            config_dark,
            write_lock: Mutex::new(()),
        };
        store.migrate_legacy_slots();
        store
    }

    /// Configured per-upload size limit, in bytes. Used by the upload
    /// handlers to stream-limit the multipart field and to bound the
    /// request body (`DefaultBodyLimit`).
    pub fn max_size_bytes(&self) -> i64 {
        self.max_size_bytes
    }

    /// Take the mutation lock. A poisoned lock (a panicking writer) is
    /// recovered: the filesystem state is still consistent because every
    /// write is a temp-file + rename.
    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Unique hidden temp path in `dir` for a write of `name`:
    /// `.{name}.{pid}.{counter}.tmp`.
    fn temp_path(dir: &Path, name: &str) -> PathBuf {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        dir.join(format!(".{name}.{}.{counter}.tmp", std::process::id()))
    }

    /// Write `data` to `dest` via a uniquely named temp file + rename, so
    /// a concurrent reader never sees a partial file. The temp file is
    /// removed when the write or the rename fails.
    fn write_atomic(dir: &Path, name: &str, dest: &Path, data: &[u8]) -> io::Result<()> {
        let tmp = Self::temp_path(dir, name);
        let result = fs::write(&tmp, data).and_then(|()| fs::rename(&tmp, dest));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// True when `path` is a regular file that is not a symlink.
    ///
    /// `symlink_metadata` does not follow links, so a symlink planted in
    /// the store directory is skipped rather than read through. Residual
    /// TOCTOU: the read below resolves the path again, so a local
    /// attacker who can already write inside the store directory could
    /// swap the entry between the check and the open. That requires a
    /// pre-existing local foothold (KA-18, Low) — accepted and
    /// documented here.
    fn is_regular_file(path: &Path) -> bool {
        fs::symlink_metadata(path)
            .map(|meta| meta.file_type().is_file())
            .unwrap_or(false)
    }

    /// Remove the pre-hardening fixed-name temp files opportunistically
    /// (`.{name}.tmp`); best effort only.
    fn cleanup_legacy_tmp(dir: &Path, name: &str) {
        let _ = fs::remove_file(dir.join(format!(".{name}.tmp")));
    }

    /// Validated content type stored in the `<slot>.meta` sidecar, or
    /// `None` when the sidecar is missing, unreadable, or holds anything
    /// outside the image allow-list (a tampered sidecar cannot inject an
    /// arbitrary Content-Type or header bytes).
    fn stored_content_type(&self, slot: Slot) -> Option<String> {
        let path = self.dir.join(format!("{}.meta", slot.as_str()));
        if !Self::is_regular_file(&path) {
            return None;
        }
        let raw = fs::read_to_string(&path).ok()?;
        let normalized = raw.trim().to_ascii_lowercase();
        IMAGE_TYPES
            .contains(&normalized.as_str())
            .then_some(normalized)
    }

    fn themes_dir(&self, mode: ThemeMode) -> PathBuf {
        self.dir.join(THEMES_SUBDIR).join(mode.as_str())
    }

    fn selection_path(&self) -> PathBuf {
        self.dir.join(SELECTION_FILE)
    }

    fn variant_path(&self, mode: ThemeMode, name: &str) -> PathBuf {
        self.themes_dir(mode).join(name)
    }

    /// Sorted names of `*.css` files in the mode's subfolder
    /// (auto-discovery; the identifier is the full file name including
    /// `.css`).
    pub fn list_variants(&self, mode: ThemeMode) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.themes_dir(mode))
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter_map(|e| {
                        // `DirEntry::file_type` does not follow symlinks, so a
                        // planted symlink is neither listed nor served.
                        if !e.file_type().ok()?.is_file() {
                            return None;
                        }
                        let name = e.file_name().into_string().ok()?;
                        if !name.ends_with(".css") {
                            return None;
                        }
                        // Only names that survive the strict sanitizer are
                        // exposed: the name is later joined into a path.
                        (Self::sanitize_variant_name(&name).ok().as_deref()
                            == Some(name.as_str()))
                        .then_some(name)
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Sanitize a variant file name: lowercase, `[a-z0-9._-]` only,
    /// must end `.css`, no path separators, no `..`, non-empty base
    /// that starts with a letter or digit.
    pub fn sanitize_variant_name(name: &str) -> Result<String, StoreError> {
        let reject = |reason: &'static str| {
            Err(StoreError::InvalidName {
                name: name.to_string(),
                reason,
            })
        };
        let lower = name.trim().to_ascii_lowercase();
        if lower.len() < 5 {
            return reject("name must end with '.css' and have a non-empty base");
        }
        if !lower.ends_with(".css") {
            return reject("name must end with '.css'");
        }
        if lower.contains("..") {
            return reject("name must not contain '..'");
        }
        if lower.contains('/') || lower.contains('\\') {
            return reject("name must not contain path separators");
        }
        if !lower
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
        {
            return reject("name may only contain a-z, 0-9, '.', '_' and '-'");
        }
        let base = &lower[..lower.len() - 4];
        if base.starts_with('.') {
            return reject("name must start with a letter or digit");
        }
        Ok(lower)
    }

    /// Validate and persist a theme variant upload into the mode's
    /// folder; returns the stored (sanitized) name. CSS is stored
    /// verbatim; collisions are rejected within the mode folder.
    pub fn store_variant(
        &self,
        mode: ThemeMode,
        name: &str,
        content_type: &str,
        data: &[u8],
    ) -> Result<String, StoreError> {
        let _guard = self.lock();
        let name = Self::sanitize_variant_name(name)?;
        let normalized = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if normalized != "text/css" {
            return Err(StoreError::InvalidType {
                content_type: normalized,
                allowed: vec!["text/css".to_string()],
            });
        }
        if data.len() as i64 > self.max_size_bytes {
            return Err(StoreError::TooLarge {
                size: data.len(),
                limit: self.max_size_bytes,
            });
        }
        let dir = self.themes_dir(mode);
        let dest = self.variant_path(mode, &name);
        // symlink_metadata: a dangling symlink planted at the destination
        // still counts as "already exists" (rename would replace it).
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(StoreError::AlreadyExists { name });
        }
        let existing = self.list_variants(mode).len();
        if existing >= MAX_VARIANTS_PER_MODE {
            return Err(StoreError::VariantLimit {
                mode: mode.as_str(),
                limit: MAX_VARIANTS_PER_MODE,
            });
        }
        fs::create_dir_all(&dir)?;
        Self::cleanup_legacy_tmp(&dir, &name);
        // Unique temp file + rename so a partial write is never served.
        Self::write_atomic(&dir, &name, &dest, data)?;
        Ok(name)
    }

    /// Delete a variant file from the mode's folder and clear that
    /// mode's selection entry if it points at the file. Unknown names
    /// are an error.
    pub fn remove_variant(&self, mode: ThemeMode, name: &str) -> Result<(), StoreError> {
        let _guard = self.lock();
        let name = Self::sanitize_variant_name(name)?;
        let path = self.variant_path(mode, &name);
        // Symlinks are not variants (list_variants skips them); removing
        // only ever unlinks a regular file.
        if !Self::is_regular_file(&path) {
            return Err(StoreError::UnknownVariant { name });
        }
        fs::remove_file(&path)?;
        let mut selection = self.selection();
        if selection.get(mode).as_deref() == Some(name.as_str()) {
            selection.set(mode, None);
            self.save_selection(&selection)?;
        }
        Ok(())
    }

    /// Set or clear the stored selection for one mode. Setting a name
    /// requires the variant to exist on disk; clearing is always fine.
    pub fn select_variant(&self, mode: ThemeMode, name: Option<String>) -> Result<(), StoreError> {
        let _guard = self.lock();
        let Some(name) = name else {
            let mut selection = self.selection();
            if selection.get(mode).is_some() {
                selection.set(mode, None);
                self.save_selection(&selection)?;
            }
            return Ok(());
        };
        let name = Self::sanitize_variant_name(&name)?;
        if !Self::is_regular_file(&self.variant_path(mode, &name)) {
            return Err(StoreError::UnknownVariant { name });
        }
        let mut selection = self.selection();
        selection.set(mode, Some(name));
        self.save_selection(&selection)?;
        Ok(())
    }

    /// Stored selection; a corrupt or missing file reads as empty
    /// (corrupt files log a warning, never panic).
    pub fn selection(&self) -> ThemeSelection {
        let path = self.selection_path();
        // A symlinked selection file is not read (same policy as slot and
        // variant reads).
        if fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            tracing::warn!(
                "customization selection {} is a symlink; ignoring it",
                path.display()
            );
            return ThemeSelection::default();
        }
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| {
                tracing::warn!("corrupt customization selection file; ignoring it ({})", path.display());
                ThemeSelection::default()
            }),
            Err(_) => ThemeSelection::default(),
        }
    }

    fn save_selection(&self, selection: &ThemeSelection) -> Result<(), StoreError> {
        fs::create_dir_all(&self.dir)?;
        Self::cleanup_legacy_tmp(&self.dir, SELECTION_FILE);
        let body = serde_json::to_string(selection).expect("selection serializes");
        Self::write_atomic(&self.dir, SELECTION_FILE, &self.selection_path(), body.as_bytes())?;
        Ok(())
    }

    /// Effective variant for a mode: stored selection → config name
    /// (validated against the discovered list; missing → warn + fall
    /// through) → none.
    pub fn effective_variant(&self, mode: ThemeMode) -> Option<String> {
        if let Some(name) = self.selection().get(mode) {
            // Validate the stored selection name before it is ever joined
            // into a path. A tampered selection.json (`../../x`) is
            // treated as unset.
            match Self::sanitize_variant_name(&name) {
                Ok(clean) => return Some(clean),
                Err(_) => tracing::warn!(
                    "ignoring invalid stored theme selection {name:?} for {} mode",
                    mode.as_str()
                ),
            }
        }
        let config = match mode {
            ThemeMode::Light => &self.config_light,
            ThemeMode::Dark => &self.config_dark,
        };
        if config.is_empty() {
            return None;
        }
        if self.list_variants(mode).iter().any(|v| v == config) {
            return Some(config.clone());
        }
        tracing::warn!(
            "configured theme variant '{config}' for {} mode was not found in {}; \
             falling back to the built-in default",
            mode.as_str(),
            self.themes_dir(mode).display()
        );
        None
    }

    /// Read the effective variant for serving: (content_type, bytes)
    /// or `None` for the built-in default.
    pub fn read_variant(&self, mode: ThemeMode) -> Result<Option<(String, Vec<u8>)>, StoreError> {
        let Some(name) = self.effective_variant(mode) else {
            return Ok(None);
        };
        // Re-validate before joining (effective_variant already did; this
        // keeps the path-join invariant local to the read).
        let Ok(name) = Self::sanitize_variant_name(&name) else {
            tracing::warn!("ignoring invalid theme variant name {name:?}");
            return Ok(None);
        };
        let path = self.variant_path(mode, &name);
        if !Self::is_regular_file(&path) {
            if fs::symlink_metadata(&path).is_ok() {
                tracing::warn!(
                    "theme variant {} is not a regular file; refusing to serve it",
                    path.display()
                );
            }
            return Ok(None);
        }
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some(("text/css".to_string(), bytes)))
    }

    /// Startup migration: legacy `theme-light` / `theme-dark` files in
    /// the customization root move to `themes/theme-light.css` /
    /// `themes/theme-dark.css` and seed the stored selection. Legacy
    /// `.meta` sidecars are removed; a collision with an existing
    /// variant file drops the legacy file (warn).
    fn migrate_legacy_slots(&self) {
        let _guard = self.lock();
        for (mode, slot) in [(ThemeMode::Light, "theme-light"), (ThemeMode::Dark, "theme-dark")] {
            let legacy = self.dir.join(slot);
            if !legacy.is_file() {
                let _ = fs::remove_file(self.dir.join(format!("{slot}.meta")));
                continue;
            }
            let target_name = format!("{slot}.css");
            if self.variant_path(mode, &target_name).exists() {
                tracing::warn!(
                    "legacy theme file {} collides with {}; removing the legacy file",
                    legacy.display(),
                    self.variant_path(mode, &target_name).display()
                );
                let _ = fs::remove_file(&legacy);
            } else if fs::create_dir_all(self.themes_dir(mode)).is_ok() {
                match fs::rename(&legacy, self.variant_path(mode, &target_name)) {
                    Ok(()) => {
                        let mut selection = self.selection();
                        if selection.get(mode).is_none() {
                            selection.set(mode, Some(target_name));
                            if let Err(e) = self.save_selection(&selection) {
                                tracing::warn!("could not seed theme selection: {e:?}");
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("could not migrate legacy theme file {}: {e}", legacy.display())
                    }
                }
            }
            let _ = fs::remove_file(self.dir.join(format!("{slot}.meta")));
        }
    }

    /// Validate, sanitize (SVG images only) and persist an image-slot
    /// upload; returns the updated manifest entry.
    pub fn store(
        &self,
        slot: Slot,
        content_type: &str,
        data: &[u8],
    ) -> Result<SlotEntry, StoreError> {
        let _guard = self.lock();
        let normalized = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !IMAGE_TYPES.contains(&normalized.as_str()) {
            return Err(StoreError::InvalidType {
                content_type: normalized.clone(),
                allowed: IMAGE_TYPES.iter().map(|t| t.to_string()).collect(),
            });
        }
        if data.len() as i64 > self.max_size_bytes {
            return Err(StoreError::TooLarge {
                size: data.len(),
                limit: self.max_size_bytes,
            });
        }

        // SVG images are parsed and re-serialized against the allow-list
        // at write time. PNG is stored verbatim after the magic-byte check
        // (the sanitizer is SVG-specific).
        let bytes: Vec<u8> = if normalized == "image/svg+xml" {
            let text = std::str::from_utf8(data).map_err(|_| StoreError::InvalidSvg {
                message: "SVG upload must be UTF-8 encoded XML text.".to_string(),
            })?;
            sanitize_svg(text)
                .map_err(|e| StoreError::InvalidSvg {
                    message: e.message().to_string(),
                })?
                .into_bytes()
        } else {
            if data.len() < PNG_SIGNATURE.len() || data[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
                return Err(StoreError::InvalidImage {
                    message: "Content does not look like a PNG image (missing PNG signature)."
                        .to_string(),
                });
            }
            data.to_vec()
        };

        fs::create_dir_all(&self.dir)?;
        let image_path = self.dir.join(slot.as_str());
        let meta_name = format!("{}.meta", slot.as_str());
        let meta_path = self.dir.join(&meta_name);
        Self::cleanup_legacy_tmp(&self.dir, slot.as_str());
        // Under the mutation lock: the image lands first, then the content
        // type sidecar. A failure between the two leaves at most a new
        // image with a stale meta (both are re-written by the next upload
        // of this slot, which repairs the pair — it is not a torn file,
        // each rename is atomic). A reader that slips in between sees a
        // complete file with the previous content type.
        Self::write_atomic(&self.dir, slot.as_str(), &image_path, &bytes)?;
        Self::write_atomic(&self.dir, &meta_name, &meta_path, normalized.as_bytes())?;

        Ok(self.entry(slot))
    }

    /// Remove an image override (no-op when absent).
    pub fn remove(&self, slot: Slot) -> Result<(), StoreError> {
        let _guard = self.lock();
        Self::cleanup_legacy_tmp(&self.dir, slot.as_str());
        for path in [
            self.dir.join(slot.as_str()),
            self.dir.join(format!("{}.meta", slot.as_str())),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Read an image override for serving: (content_type, bytes) or `None`.
    pub fn read(&self, slot: Slot) -> Result<Option<(String, Vec<u8>)>, StoreError> {
        let path = self.dir.join(slot.as_str());
        if !Self::is_regular_file(&path) {
            if fs::symlink_metadata(&path).is_ok() {
                tracing::warn!(
                    "customization slot {} is not a regular file; refusing to serve it",
                    path.display()
                );
            }
            return Ok(None);
        }
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // The sidecar content type is validated against the image
        // allow-list, so a tampered `<slot>.meta` cannot serve arbitrary
        // Content-Type values.
        let content_type = self
            .stored_content_type(slot)
            .unwrap_or_else(|| "application/octet-stream".to_string());
        Ok(Some((content_type, bytes)))
    }

    /// Manifest entry for one image slot (present/absent derived from disk).
    pub fn entry(&self, slot: Slot) -> SlotEntry {
        // symlink_metadata: a symlink in the slot position is not an
        // override (and is not served by `read`).
        match fs::symlink_metadata(self.dir.join(slot.as_str())) {
            Ok(meta) if meta.file_type().is_file() => SlotEntry {
                present: true,
                content_type: self.stored_content_type(slot),
                updated_at: meta
                    .modified()
                    .ok()
                    .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64),
            },
            _ => SlotEntry {
                present: false,
                content_type: None,
                updated_at: None,
            },
        }
    }

    fn mtime_secs(&self, path: &std::path::Path) -> Option<i64> {
        // symlink_metadata so a symlinked entry does not contribute a
        // version from outside the store.
        fs::symlink_metadata(path)
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() as i64)
    }

    fn theme_info(&self, mode: ThemeMode) -> ThemeModeInfo {
        let available = self.list_variants(mode);
        let config = match mode {
            ThemeMode::Light => &self.config_light,
            ThemeMode::Dark => &self.config_dark,
        };
        let config_selected = if config.is_empty() {
            None
        } else {
            Some(config.clone())
        };
        if let Some(name) = self.selection().get(mode) {
            match Self::sanitize_variant_name(&name) {
                Ok(clean) => {
                    return ThemeModeInfo {
                        available: available.clone(),
                        selected: Some(clean),
                        config_selected,
                        source: "selection",
                    };
                }
                Err(_) => tracing::warn!(
                    "ignoring invalid stored theme selection {name:?} for {} mode",
                    mode.as_str()
                ),
            }
        }
        if let Some(name) = &config_selected {
            if available.iter().any(|v| v == name) {
                return ThemeModeInfo {
                    available: available.clone(),
                    selected: Some(name.clone()),
                    config_selected,
                    source: "config",
                };
            }
        }
        ThemeModeInfo {
            available,
            selected: None,
            config_selected,
            source: "builtin",
        }
    }

    /// Full manifest: four image slots, the theme section and the
    /// cache-busting version (max mtime across slot files, variant
    /// files and the selection file).
    pub fn manifest(&self) -> Manifest {
        let slots = Slot::ALL
            .iter()
            .map(|&s| (s.as_str().to_string(), self.entry(s)))
            .collect::<Vec<_>>();
        let mut mtimes: Vec<i64> = slots.iter().filter_map(|(_, e)| e.updated_at).collect();
        for mode in ThemeMode::ALL {
            for name in self.list_variants(mode) {
                mtimes.extend(self.mtime_secs(&self.variant_path(mode, &name)));
            }
        }
        mtimes.extend(self.mtime_secs(&self.selection_path()));
        let version = mtimes.iter().max().copied().unwrap_or(0).to_string();
        let theme = ThemeManifest {
            light: self.theme_info(ThemeMode::Light),
            dark: self.theme_info(ThemeMode::Dark),
        };
        Manifest {
            version,
            slots,
            theme,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (CustomizationStore, tempfile::TempDir) {
        store_with_config("", "")
    }

    fn store_with_config(light: &str, dark: &str) -> (CustomizationStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = CustomizationStore::new(
            dir.path().to_path_buf(),
            1024,
            light.to_string(),
            dark.to_string(),
        );
        (s, dir)
    }

    #[test]
    fn slot_parse_roundtrip() {
        for slot in Slot::ALL {
            assert_eq!(Slot::parse(slot.as_str()), Some(slot));
        }
        assert_eq!(Slot::parse("nope"), None);
        assert_eq!(Slot::parse("theme-light"), None, "theme slots left the Slot enum");
        assert_eq!(Slot::parse("../escape"), None);
    }

    #[test]
    fn image_slot_rejects_css_type() {
        let (s, _dir) = store();
        let err = s.store(Slot::LogoLight, "text/css", b":root{}").unwrap_err();
        assert!(matches!(err, StoreError::InvalidType { .. }));
    }

    #[test]
    fn store_and_read_roundtrip_svg() {
        let (s, _dir) = store();
        // The sanitizer re-serializes against the allow-list: the event
        // handler is gone, the shape survives.
        let entry = s
            .store(
                Slot::LogoLight,
                "image/svg+xml",
                br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><path d="M0 0"/></svg>"#,
            )
            .expect("store should succeed");
        assert!(entry.present);
        let (ctype, bytes) = s.read(Slot::LogoLight).expect("read").expect("present");
        assert_eq!(ctype, "image/svg+xml");
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(
            text,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0"/></svg>"#
        );
        assert!(!text.contains("onload"), "sanitized on write");
    }

    #[test]
    fn svg_with_active_or_unknown_content_is_rejected() {
        let (s, _dir) = store();
        for payload in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><style>@import url(x.css);</style></svg>"#,
            r#"<!DOCTYPE svg [<!ENTITY x "y">]><svg xmlns="http://www.w3.org/2000/svg"/>"#,
            r#"<svg><path d="M0 0"/></svg>"#,
            "not xml",
        ] {
            let err = s
                .store(Slot::LogoLight, "image/svg+xml", payload.as_bytes())
                .expect_err("payload must be rejected");
            assert!(
                matches!(err, StoreError::InvalidSvg { .. }),
                "payload {payload} gave {err:?}"
            );
        }
        // Nothing was written by the rejected uploads.
        assert!(!s.entry(Slot::LogoLight).present);
        assert!(s.read(Slot::LogoLight).expect("read").is_none());
    }

    #[test]
    fn non_utf8_svg_is_rejected() {
        let (s, _dir) = store();
        let err = s.store(Slot::LogoLight, "image/svg+xml", &[0xff, 0xfe, 0x00]).unwrap_err();
        assert!(matches!(err, StoreError::InvalidSvg { .. }), "{err:?}");
    }

    #[test]
    fn png_is_stored_verbatim() {
        let (s, _dir) = store();
        s.store(Slot::FaviconDark, "image/png", &PNG_SIGNATURE).expect("store");
        let (_, bytes) = s.read(Slot::FaviconDark).expect("read").expect("present");
        assert_eq!(bytes, PNG_SIGNATURE.to_vec());
    }

    #[test]
    fn png_magic_bytes_are_required() {
        let (s, _dir) = store();
        for payload in [
            b"not a png".as_slice(),
            b"<html><script>alert(1)</script></html>",
            &PNG_SIGNATURE[..4],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x00],
        ] {
            let err = s
                .store(Slot::LogoLight, "image/png", payload)
                .expect_err("magic bytes must be enforced");
            assert!(
                matches!(err, StoreError::InvalidImage { .. }),
                "payload {payload:?} gave {err:?}"
            );
        }
        assert!(!s.entry(Slot::LogoLight).present);
    }

    #[test]
    fn content_type_parameters_are_stripped() {
        let (s, _dir) = store();
        s.store(
            Slot::LogoDark,
            "image/svg+xml; charset=utf-8",
            br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
        )
        .expect("store");
        let (ctype, _) = s.read(Slot::LogoDark).expect("read").expect("present");
        assert_eq!(ctype, "image/svg+xml");
    }

    #[test]
    fn unsupported_type_is_rejected() {
        let (s, _dir) = store();
        let err = s.store(Slot::LogoLight, "image/gif", b"GIF8").unwrap_err();
        assert!(matches!(err, StoreError::InvalidType { .. }));
    }

    #[test]
    fn oversized_upload_is_rejected() {
        let (s, _dir) = store();
        let err = s.store(Slot::LogoLight, "image/png", &[0u8; 2048]).unwrap_err();
        assert!(matches!(err, StoreError::TooLarge { size: 2048, limit: 1024 }));
    }

    #[test]
    fn remove_restores_absent_entry() {
        let (s, _dir) = store();
        s.store(Slot::LogoLight, "image/png", &PNG_SIGNATURE).expect("store");
        s.remove(Slot::LogoLight).expect("remove");
        assert!(!s.entry(Slot::LogoLight).present);
        s.remove(Slot::LogoLight).expect("remove of absent slot");
    }

    #[test]
    fn manifest_lists_all_slots_and_versions() {
        let (s, _dir) = store();
        s.store(Slot::FaviconLight, "image/png", &PNG_SIGNATURE).expect("store");
        let m = s.manifest();
        let names: Vec<&str> = m.slots.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["logo-light", "logo-dark", "favicon-light", "favicon-dark"]);
        assert!(m.slots[2].1.present);
        assert_eq!(m.version, m.slots[2].1.updated_at.unwrap().to_string());
    }

    #[test]
    fn missing_file_reads_as_none() {
        let (s, _dir) = store();
        assert!(s.read(Slot::LogoDark).expect("read").is_none());
    }

    #[test]
    fn variant_name_sanitization() {
        assert_eq!(
            CustomizationStore::sanitize_variant_name("Corporate.CSS").expect("valid name"),
            "corporate.css".to_string()
        );
        for bad in [
            "", "style", ".css", ".hidden.css", "..css", "a..css", "a/b.css", "a\\b.css",
            "a b.css", "стиль.css",
        ] {
            assert!(
                CustomizationStore::sanitize_variant_name(bad).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn variant_store_list_roundtrip() {
        let (s, _dir) = store();
        let name = s
            .store_variant(ThemeMode::Light, "Corp.CSS", "text/css; charset=utf-8", b":root{}")
            .expect("store");
        assert_eq!(name, "corp.css", "name is lowercased");
        assert_eq!(s.list_variants(ThemeMode::Light), vec!["corp.css".to_string()]);
    }

    #[test]
    fn variant_store_rejects_bad_type_collision_and_size() {
        let (s, _dir) = store();
        s.store_variant(ThemeMode::Light, "a.css", "text/css", b":root{}").expect("store");
        assert!(matches!(
            s.store_variant(ThemeMode::Light, "a.css", "text/css", b":root{}").unwrap_err(),
            StoreError::AlreadyExists { .. }
        ));
        assert!(matches!(
            s.store_variant(ThemeMode::Light, "b.css", "image/png", b"png").unwrap_err(),
            StoreError::InvalidType { .. }
        ));
        assert!(matches!(
            s.store_variant(ThemeMode::Light, "c.css", "text/css", &[b'x'; 2048]).unwrap_err(),
            StoreError::TooLarge { .. }
        ));
    }

    #[test]
    fn select_clear_and_precedence() {
        let (s, _dir) = store_with_config("corp.css", "");
        // Config names a missing file → falls through to built-in.
        assert_eq!(s.effective_variant(ThemeMode::Light), None);
        // Upload the file → config now resolves.
        s.store_variant(ThemeMode::Light, "corp.css", "text/css", b":root{}").expect("store");
        assert_eq!(s.effective_variant(ThemeMode::Light), Some("corp.css".to_string()));
        // Page selection wins over config.
        s.store_variant(ThemeMode::Light, "other.css", "text/css", b":root{}").expect("store");
        s.select_variant(ThemeMode::Light, Some("other.css".to_string())).expect("select");
        assert_eq!(s.effective_variant(ThemeMode::Light), Some("other.css".to_string()));
        // Clearing falls back to config.
        s.select_variant(ThemeMode::Light, None).expect("clear");
        assert_eq!(s.effective_variant(ThemeMode::Light), Some("corp.css".to_string()));
        // Dark mode has no config and no selection → built-in.
        assert_eq!(s.effective_variant(ThemeMode::Dark), None);
    }

    #[test]
    fn select_unknown_variant_is_rejected() {
        let (s, _dir) = store();
        assert!(matches!(
            s.select_variant(ThemeMode::Dark, Some("nope.css".to_string())).unwrap_err(),
            StoreError::UnknownVariant { .. }
        ));
    }

    #[test]
    fn remove_variant_clears_selection() {
        let (s, _dir) = store();
        s.store_variant(ThemeMode::Light, "a.css", "text/css", b":root{}").expect("store");
        s.select_variant(ThemeMode::Light, Some("a.css".to_string())).expect("select");
        s.remove_variant(ThemeMode::Light, "a.css").expect("remove");
        assert_eq!(s.effective_variant(ThemeMode::Light), None);
        assert_eq!(s.selection().light, None);
        assert!(matches!(
            s.remove_variant(ThemeMode::Light, "a.css").unwrap_err(),
            StoreError::UnknownVariant { .. }
        ));
    }

    #[test]
    fn corrupt_selection_file_reads_as_empty() {
        let (s, dir) = store();
        fs::write(dir.path().join(SELECTION_FILE), b"{not json").unwrap();
        assert_eq!(s.selection(), ThemeSelection::default());
        assert_eq!(s.effective_variant(ThemeMode::Light), None);
    }

    #[test]
    fn migration_moves_legacy_files_and_seeds_selection() {
        let (_s, dir) = store();
        // The first store() already migrated (nothing to do); write the
        // legacy layout afterwards and migrate again via a fresh store.
        fs::write(dir.path().join("theme-light"), b":root{--a:1}").unwrap();
        fs::write(dir.path().join("theme-light.meta"), b"text/css").unwrap();
        fs::write(dir.path().join("theme-dark"), b":root{--b:2}").unwrap();
        let s2 = CustomizationStore::new(dir.path().to_path_buf(), 1024, String::new(), String::new());
        assert_eq!(
            s2.list_variants(ThemeMode::Light),
            vec!["theme-light.css".to_string()]
        );
        assert_eq!(
            s2.list_variants(ThemeMode::Dark),
            vec!["theme-dark.css".to_string()]
        );
        assert_eq!(s2.selection().light.as_deref(), Some("theme-light.css"));
        assert_eq!(s2.selection().dark.as_deref(), Some("theme-dark.css"));
        assert!(!dir.path().join("theme-light").exists());
        assert!(!dir.path().join("theme-light.meta").exists());
        let (ctype, bytes) = s2.read_variant(ThemeMode::Light).expect("read").expect("present");
        assert_eq!(ctype, "text/css");
        assert_eq!(bytes, b":root{--a:1}".to_vec());
    }

    #[test]
    fn version_bumps_on_variant_and_selection_changes() {
        let (s, _dir) = store();
        assert_eq!(s.manifest().version, "0");
        s.store_variant(ThemeMode::Light, "a.css", "text/css", b":root{}").expect("store");
        let v1 = s.manifest().version.clone();
        assert_ne!(v1, "0");
        // The version has 1-second granularity (max mtime); wait so the
        // selection file lands in a later second and the bump is visible.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        s.select_variant(ThemeMode::Light, Some("a.css".to_string())).expect("select");
        assert_ne!(s.manifest().version, v1, "selection change must bump the version");
    }

    #[test]
    fn manifest_theme_section_shape() {
        let (s, _dir) = store_with_config("corp.css", "");
        s.store_variant(ThemeMode::Light, "corp.css", "text/css", b":root{}").expect("store");
        let m = s.manifest();
        assert_eq!(m.theme.light.available, vec!["corp.css".to_string()]);
        assert_eq!(m.theme.dark.available, Vec::<String>::new());
        assert_eq!(m.theme.light.source, "config");
        assert_eq!(m.theme.light.selected.as_deref(), Some("corp.css"));
        assert_eq!(m.theme.light.config_selected.as_deref(), Some("corp.css"));
        assert_eq!(m.theme.dark.source, "builtin");
        assert_eq!(m.theme.dark.selected, None);
        assert_eq!(m.theme.dark.config_selected, None);
    }

    #[test]
    fn folders_are_separate_namespaces() {
        let (s, _dir) = store();
        s.store_variant(ThemeMode::Light, "a.css", "text/css", b":root{}")
            .expect("store");
        s.store_variant(ThemeMode::Dark, "a.css", "text/css", b":root{--d:1}")
            .expect("store");
        assert_eq!(s.list_variants(ThemeMode::Light), vec!["a.css".to_string()]);
        assert_eq!(s.list_variants(ThemeMode::Dark), vec!["a.css".to_string()]);
        // Select in both modes so the later read proves the light copy
        // (file and selection) survives the dark removal.
        s.select_variant(ThemeMode::Light, Some("a.css".to_string()))
            .expect("select");
        s.select_variant(ThemeMode::Dark, Some("a.css".to_string()))
            .expect("select");
        // Removing the dark copy leaves the light copy untouched and
        // clears only the dark selection entry.
        s.remove_variant(ThemeMode::Dark, "a.css").expect("remove");
        assert_eq!(s.selection().dark, None);
        let (ctype, bytes) = s.read_variant(ThemeMode::Light).expect("read").expect("present");
        assert_eq!(ctype, "text/css");
        assert_eq!(bytes, b":root{}".to_vec());
        assert!(matches!(
            s.remove_variant(ThemeMode::Dark, "a.css").unwrap_err(),
            StoreError::UnknownVariant { .. }
        ));
    }

    #[test]
    fn variant_quota_is_enforced_per_mode() {
        let (s, _dir) = store();
        for i in 0..MAX_VARIANTS_PER_MODE {
            s.store_variant(ThemeMode::Light, &format!("v{i}.css"), "text/css", b":root{}")
                .unwrap_or_else(|e| panic!("variant {i} rejected: {e:?}"));
        }
        assert_eq!(s.list_variants(ThemeMode::Light).len(), MAX_VARIANTS_PER_MODE);
        let err = s
            .store_variant(ThemeMode::Light, "overflow.css", "text/css", b":root{}")
            .expect_err("quota must reject");
        match err {
            StoreError::VariantLimit { mode, limit } => {
                assert_eq!(mode, "light");
                assert_eq!(limit, MAX_VARIANTS_PER_MODE);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // The other mode has its own quota.
        s.store_variant(ThemeMode::Dark, "overflow.css", "text/css", b":root{}")
            .expect("dark mode has its own quota");
    }

    #[test]
    fn unique_temp_files_are_cleaned_up() {
        let (s, dir) = store();
        s.store(Slot::LogoLight, "image/png", &PNG_SIGNATURE).expect("store");
        s.store_variant(ThemeMode::Light, "a.css", "text/css", b":root{}").expect("store");
        s.select_variant(ThemeMode::Light, Some("a.css".to_string())).expect("select");
        // No hidden temp files are left behind anywhere in the store.
        fn walk(dir: &Path, leftovers: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).expect("read_dir") {
                let entry = entry.expect("entry");
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, leftovers);
                } else if entry.file_name().to_string_lossy().ends_with(".tmp") {
                    leftovers.push(path);
                }
            }
        }
        let mut leftovers = Vec::new();
        walk(dir.path(), &mut leftovers);
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        // Old fixed-name temp files are cleaned opportunistically on the
        // next write of the same name.
        fs::write(dir.path().join(".logo-light.tmp"), b"stale").unwrap();
        fs::write(dir.path().join(".selection.json.tmp"), b"stale").unwrap();
        s.store(Slot::LogoLight, "image/png", &PNG_SIGNATURE).expect("store");
        s.select_variant(ThemeMode::Light, Some("a.css".to_string())).expect("select");
        assert!(!dir.path().join(".logo-light.tmp").exists());
        assert!(!dir.path().join(".selection.json.tmp").exists());
    }

    #[test]
    fn tampered_selection_cannot_escape_the_store() {
        let (s, dir) = store();
        // A valid outside file that a naive join would serve.
        let outside = dir.path().join("outside.css");
        fs::write(&outside, b"body{background:url(https://evil.example/)}").unwrap();
        fs::write(
            dir.path().join(SELECTION_FILE),
            br#"{"light":"../../outside.css","dark":"../outside.css"}"#,
        )
        .unwrap();
        // The traversal name is ignored (sanitize fails: no .css suffix /
        // contains '..'), so the effective variant falls through.
        assert_eq!(s.effective_variant(ThemeMode::Light), None);
        assert!(s.read_variant(ThemeMode::Light).expect("read").is_none());
        assert!(s.read_variant(ThemeMode::Dark).expect("read").is_none());
        let m = s.manifest();
        assert_eq!(m.theme.light.selected, None);
        assert_eq!(m.theme.dark.selected, None);
        assert_eq!(m.theme.light.source, "builtin");
    }

    #[test]
    fn stored_content_type_is_validated_on_read() {
        let (s, dir) = store();
        s.store(Slot::LogoLight, "image/png", &PNG_SIGNATURE).expect("store");
        // Tampered sidecar: an arbitrary / header-injecting value is not
        // served; the read falls back to application/octet-stream.
        fs::write(dir.path().join("logo-light.meta"), b"text/html\r\nX: y").unwrap();
        let (ctype, _) = s.read(Slot::LogoLight).expect("read").expect("present");
        assert_eq!(ctype, "application/octet-stream");
        assert_eq!(s.entry(Slot::LogoLight).content_type, None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_the_store_are_not_served() {
        let (s, dir) = store();
        let outside = dir.path().join("outside.png");
        fs::write(&outside, &PNG_SIGNATURE).unwrap();
        // 1. A symlink planted in a slot position is neither reported in
        //    the manifest nor served.
        std::os::unix::fs::symlink(&outside, dir.path().join("logo-light")).unwrap();
        fs::write(dir.path().join("logo-light.meta"), b"image/png").unwrap();
        assert!(!s.entry(Slot::LogoLight).present);
        assert!(s.read(Slot::LogoLight).expect("read").is_none());

        // 2. A symlinked theme variant is not listed, cannot be selected
        //    and is not served.
        fs::create_dir_all(dir.path().join("themes").join("light")).unwrap();
        let outside_css = dir.path().join("outside.css");
        fs::write(&outside_css, b"body{}").unwrap();
        std::os::unix::fs::symlink(&outside_css, dir.path().join("themes/light/evil.css")).unwrap();
        assert!(s.list_variants(ThemeMode::Light).is_empty());
        assert!(matches!(
            s.select_variant(ThemeMode::Light, Some("evil.css".to_string())).unwrap_err(),
            StoreError::UnknownVariant { .. }
        ));
        fs::write(dir.path().join(SELECTION_FILE), br#"{"light":"evil.css"}"#).unwrap();
        assert!(s.read_variant(ThemeMode::Light).expect("read").is_none());
    }
}
