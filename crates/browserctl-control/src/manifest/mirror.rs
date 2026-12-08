//! Host-reported mirror status on a browser panel manifest.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{
    BrowserManifest, HostStampOutcome, default_manifest_path, manifest_path_for_root, mutate_at, now_millis,
    try_read_at,
};

/// Maximum length of [`ManifestMirror::picture_format`] in Unicode scalar values.
pub const MAX_MIRROR_PICTURE_FORMAT_CHARS: usize = 16;

/// Maximum length of [`ManifestMirror::reason`] in Unicode scalar values.
pub const MAX_MIRROR_REASON_CHARS: usize = 160;

/// Mirror status of a panel as its host reports it: how many other devices
/// watch the panel now and in which picture format the host sends it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestMirror {
    pub watchers: u32,
    /// Short display name of the picture format, for example `H.264` or `JPEG`.
    pub picture_format: String,
    /// Plain text reason when the format is not the preferred one; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ManifestMirror {
    /// Construct a validated mirror status record.
    ///
    /// # Errors
    /// Returns `InvalidInput` when `picture_format` is empty or longer than
    /// [`MAX_MIRROR_PICTURE_FORMAT_CHARS`] characters, when `reason` is
    /// `Some("")` or longer than [`MAX_MIRROR_REASON_CHARS`] characters, or
    /// when either text contains a control character.
    pub fn new(watchers: u32, picture_format: &str, reason: Option<&str>) -> std::io::Result<Self> {
        validate_mirror_texts(picture_format, reason)?;
        Ok(Self {
            watchers,
            picture_format: picture_format.to_string(),
            reason: reason.map(str::to_string),
        })
    }
}

/// Validate the display texts of a [`ManifestMirror`] value.
///
/// # Errors
/// Returns `InvalidInput` when `picture_format` is empty or longer than
/// [`MAX_MIRROR_PICTURE_FORMAT_CHARS`] characters, when `reason` is
/// `Some("")` or longer than [`MAX_MIRROR_REASON_CHARS`] characters, or
/// when either text contains a control character.
pub fn validate_mirror(mirror: &ManifestMirror) -> std::io::Result<()> {
    validate_mirror_texts(&mirror.picture_format, mirror.reason.as_deref())
}

fn validate_mirror_texts(picture_format: &str, reason: Option<&str>) -> std::io::Result<()> {
    if picture_format.is_empty()
        || picture_format.chars().count() > MAX_MIRROR_PICTURE_FORMAT_CHARS
        || picture_format.chars().any(char::is_control)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("mirror picture_format must be 1..={MAX_MIRROR_PICTURE_FORMAT_CHARS} non-control characters"),
        ));
    }
    if let Some(reason) = reason
        && (reason.is_empty()
            || reason.chars().count() > MAX_MIRROR_REASON_CHARS
            || reason.chars().any(char::is_control))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("mirror reason must be 1..={MAX_MIRROR_REASON_CHARS} non-control characters"),
        ));
    }
    Ok(())
}

/// Stamp the mirror status of `panel_local_id` for the host `host_instance`.
/// `None` clears it. Only the host that runs the panel's driver may stamp.
///
/// # Errors
/// Returns `InvalidInput` when `mirror` has invalid text, `NotFound` when the
/// panel is not live, or another error when the locked manifest transaction
/// fails. A manifest owned by another host's driver is reported as
/// [`HostStampOutcome::NotOwned`], not as an error.
pub fn sync_host_mirror(
    panel_local_id: &str,
    host_instance: &str,
    mirror: Option<&ManifestMirror>,
) -> std::io::Result<HostStampOutcome> {
    sync_host_mirror_at(
        &default_manifest_path(panel_local_id),
        panel_local_id,
        host_instance,
        mirror,
    )
}

/// Like [`sync_host_mirror`], addressing the manifest under `root` instead of
/// the process default Horizon home.
///
/// # Errors
/// Same as [`sync_host_mirror`].
pub fn sync_host_mirror_in(
    root: &Path,
    panel_local_id: &str,
    host_instance: &str,
    mirror: Option<&ManifestMirror>,
) -> std::io::Result<HostStampOutcome> {
    sync_host_mirror_at(
        &manifest_path_for_root(root, panel_local_id),
        panel_local_id,
        host_instance,
        mirror,
    )
}

fn sync_host_mirror_at(
    path: &Path,
    panel_local_id: &str,
    host_instance: &str,
    mirror: Option<&ManifestMirror>,
) -> std::io::Result<HostStampOutcome> {
    if let Some(mirror) = mirror {
        validate_mirror(mirror)?;
    }
    // Only an absent file is "not live"; a read or parse failure propagates
    // so callers that retry later do not mistake it for a missing panel.
    let current = try_read_at(path)?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("browser manifest is not live: {}", path.display()),
        )
    })?;
    if current.host.as_deref() != Some(host_instance) {
        return Ok(HostStampOutcome::NotOwned);
    }
    if current.mirror.as_ref() == mirror {
        return Ok(HostStampOutcome::Unchanged);
    }
    let mut outcome = HostStampOutcome::NotOwned;
    mutate_at(path, panel_local_id, false, |manifest| {
        if manifest.host.as_deref() != Some(host_instance) {
            return false;
        }
        if manifest.mirror.as_ref() == mirror {
            outcome = HostStampOutcome::Unchanged;
            return false;
        }
        stamp(manifest, mirror, now_millis());
        outcome = HostStampOutcome::Written;
        true
    })?;
    Ok(outcome)
}

fn stamp(manifest: &mut BrowserManifest, mirror: Option<&ManifestMirror>, now: i64) {
    manifest.mirror = mirror.cloned();
    manifest.updated_at = now;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{adopt_driver_host, driver_update_at, read_at, update_at, write_at};

    const HOST_A: &str = "host-a";
    const HOST_B: &str = "host-b";

    fn driver_manifest(host: Option<&str>) -> BrowserManifest {
        BrowserManifest {
            panel_local_id: "panel".to_string(),
            host: host.map(str::to_string),
            updated_at: 100,
            ..BrowserManifest::default()
        }
    }

    #[test]
    fn stamp_writes_value_and_second_equal_stamp_is_unchanged() {
        let root = tempfile::tempdir().expect("isolated root");
        let path = manifest_path_for_root(root.path(), "panel");
        write_at(&path, &driver_manifest(Some(HOST_A))).expect("write manifest");

        let mirror = ManifestMirror::new(2, "H.264", None).expect("valid mirror");
        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, Some(&mirror)).expect("stamp"),
            HostStampOutcome::Written
        );
        let stamped = read_at(&path).expect("read stamped");
        assert_eq!(stamped.mirror.as_ref(), Some(&mirror));
        let stamped_updated_at = stamped.updated_at;
        assert_ne!(stamped_updated_at, 100);

        // Pin updated_at to a sentinel so an accidental rewrite in the same
        // millisecond would still be caught without sleeping.
        update_at(&path, "panel", |manifest| {
            manifest.updated_at = 100;
        })
        .expect("pin updated_at");

        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, Some(&mirror)).expect("equal stamp"),
            HostStampOutcome::Unchanged
        );
        let after = read_at(&path).expect("read after unchanged");
        assert_eq!(after.updated_at, 100);
        assert_eq!(after.mirror.as_ref(), Some(&mirror));
    }

    #[test]
    fn none_clears_stamped_value_and_clearing_absent_is_unchanged() {
        let root = tempfile::tempdir().expect("isolated root");
        let path = manifest_path_for_root(root.path(), "panel");
        write_at(&path, &driver_manifest(Some(HOST_A))).expect("write manifest");

        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, None).expect("clear absent"),
            HostStampOutcome::Unchanged
        );
        assert_eq!(read_at(&path).expect("read").updated_at, 100);

        let mirror = ManifestMirror::new(1, "JPEG", Some("no hardware encoder")).expect("valid mirror");
        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, Some(&mirror)).expect("stamp"),
            HostStampOutcome::Written
        );
        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, None).expect("clear stamped"),
            HostStampOutcome::Written
        );
        assert_eq!(read_at(&path).expect("read cleared").mirror, None);

        let cleared_updated_at = read_at(&path).expect("read cleared").updated_at;
        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, None).expect("clear again"),
            HostStampOutcome::Unchanged
        );
        assert_eq!(read_at(&path).expect("read again").updated_at, cleared_updated_at);
    }

    #[test]
    fn another_host_or_hostless_manifest_is_not_owned() {
        let root = tempfile::tempdir().expect("isolated root");
        let path = manifest_path_for_root(root.path(), "panel");
        let initial = driver_manifest(Some(HOST_A));
        write_at(&path, &initial).expect("write manifest");

        let mirror = ManifestMirror::new(1, "H.264", None).expect("valid mirror");
        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_B, Some(&mirror)).expect("other host"),
            HostStampOutcome::NotOwned
        );
        assert_eq!(read_at(&path).expect("read unchanged"), initial);

        let hostless_path = manifest_path_for_root(root.path(), "legacy");
        let hostless = BrowserManifest {
            panel_local_id: "legacy".to_string(),
            host: None,
            updated_at: 100,
            ..BrowserManifest::default()
        };
        write_at(&hostless_path, &hostless).expect("write hostless");
        assert_eq!(
            sync_host_mirror_in(root.path(), "legacy", HOST_A, Some(&mirror)).expect("hostless"),
            HostStampOutcome::NotOwned
        );
        assert_eq!(read_at(&hostless_path).expect("read hostless"), hostless);
    }

    #[test]
    fn absent_manifest_returns_not_found() {
        let root = tempfile::tempdir().expect("isolated root");
        let mirror = ManifestMirror::new(1, "H.264", None).expect("valid mirror");
        let error =
            sync_host_mirror_in(root.path(), "missing", HOST_A, Some(&mirror)).expect_err("missing manifest must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn invalid_texts_are_rejected_without_writing_and_boundaries_pass() {
        let root = tempfile::tempdir().expect("isolated root");
        let path = manifest_path_for_root(root.path(), "panel");
        let initial = driver_manifest(Some(HOST_A));
        write_at(&path, &initial).expect("write manifest");

        let max_format = "A".repeat(MAX_MIRROR_PICTURE_FORMAT_CHARS);
        let max_reason = "r".repeat(MAX_MIRROR_REASON_CHARS);
        let boundary = ManifestMirror::new(3, &max_format, Some(&max_reason)).expect("boundary values pass");
        assert_eq!(boundary.picture_format.chars().count(), MAX_MIRROR_PICTURE_FORMAT_CHARS);
        assert_eq!(
            boundary.reason.as_deref().map(|r| r.chars().count()),
            Some(MAX_MIRROR_REASON_CHARS)
        );

        let too_long_format = "A".repeat(MAX_MIRROR_PICTURE_FORMAT_CHARS + 1);
        let too_long_reason = "r".repeat(MAX_MIRROR_REASON_CHARS + 1);
        let invalid_cases = [
            ManifestMirror {
                watchers: 1,
                picture_format: String::new(),
                reason: None,
            },
            ManifestMirror {
                watchers: 1,
                picture_format: too_long_format,
                reason: None,
            },
            ManifestMirror {
                watchers: 1,
                picture_format: "H.264\n".to_string(),
                reason: None,
            },
            ManifestMirror {
                watchers: 1,
                picture_format: "JPEG".to_string(),
                reason: Some(String::new()),
            },
            ManifestMirror {
                watchers: 1,
                picture_format: "JPEG".to_string(),
                reason: Some(too_long_reason),
            },
            ManifestMirror {
                watchers: 1,
                picture_format: "JPEG".to_string(),
                reason: Some("bad\treason".to_string()),
            },
        ];

        for invalid in &invalid_cases {
            assert_eq!(
                ManifestMirror::new(invalid.watchers, &invalid.picture_format, invalid.reason.as_deref())
                    .expect_err("constructor rejects invalid text")
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(
                sync_host_mirror_in(root.path(), "panel", HOST_A, Some(invalid))
                    .expect_err("stamp rejects invalid text")
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(
                read_at(&path).expect("read untouched"),
                initial,
                "invalid stamp must not write"
            );
        }

        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, Some(&boundary)).expect("boundary stamp"),
            HostStampOutcome::Written
        );
        assert_eq!(read_at(&path).expect("read boundary").mirror.as_ref(), Some(&boundary));
    }

    #[test]
    fn json_without_mirror_reads_as_none_and_none_omits_key() {
        let legacy = r#"{
            "panel_local_id": "old",
            "browser_ws": "ws://127.0.0.1:1",
            "target_id": "T1",
            "url": "https://example.com",
            "title": "Example",
            "user_active": false,
            "user_active_at": 0,
            "updated_at": 0
        }"#;
        let manifest: BrowserManifest = serde_json::from_str(legacy).expect("legacy manifest");
        assert_eq!(manifest.mirror, None);

        let encoded = serde_json::to_value(&manifest).expect("serialize");
        assert!(encoded.get("mirror").is_none(), "mirror key must be omitted when None");
    }

    #[test]
    fn driver_update_keeps_mirror_and_host_adoption_clears_it() {
        let root = tempfile::tempdir().expect("isolated root");
        let path = manifest_path_for_root(root.path(), "panel");
        write_at(&path, &driver_manifest(Some(HOST_A))).expect("write manifest");

        let mirror = ManifestMirror::new(2, "JPEG", Some("encoder busy")).expect("valid mirror");
        assert_eq!(
            sync_host_mirror_in(root.path(), "panel", HOST_A, Some(&mirror)).expect("stamp"),
            HostStampOutcome::Written
        );

        driver_update_at(&path, "panel", HOST_A, |manifest| {
            manifest.title = "Updated title".to_string();
        })
        .expect("driver update");
        let after_driver = read_at(&path).expect("read after driver update");
        assert_eq!(after_driver.title, "Updated title");
        assert_eq!(after_driver.mirror.as_ref(), Some(&mirror));

        update_at(&path, "panel", |manifest| {
            manifest.url = "https://example.org".to_string();
        })
        .expect("generic update");
        let after_update = read_at(&path).expect("read after generic update");
        assert_eq!(after_update.url, "https://example.org");
        assert_eq!(after_update.mirror.as_ref(), Some(&mirror));

        let mut same_host = after_update.clone();
        adopt_driver_host(&mut same_host, HOST_A);
        assert_eq!(same_host.mirror.as_ref(), Some(&mirror));

        let mut adopted = after_update;
        adopt_driver_host(&mut adopted, HOST_B);
        assert_eq!(adopted.host.as_deref(), Some(HOST_B));
        assert_eq!(adopted.mirror, None);
    }
}
