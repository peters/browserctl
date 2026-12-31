//! Automatic hardware `Vulkan` `ANGLE` acceleration and `SwiftShader` `WebGL`
//! fallback flags for local headless `Chromium` launches on Linux.
//!
//! Runs on the `"browser-driver"` worker thread before `Chromium` spawns so
//! device and `Vulkan` manifest checks never block an embedder UI thread.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_ICD_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_LD_CONF_BYTES: u64 = 64 * 1024;
const ALLOW_SWIFTSHADER: &str = "--enable-unsafe-swiftshader";
const VULKAN_LOADER_SONAME: &str = "libvulkan.so.1";

const DEFAULT_VULKAN_ICD_DIRS: &[&str] = &[
    "/etc/vulkan/icd.d",
    "/usr/local/share/vulkan/icd.d",
    "/usr/share/vulkan/icd.d",
    "/run/opengl-driver/share/vulkan/icd.d",
];

const DEFAULT_LIBRARY_DIRS: &[&str] = &[
    "/lib/x86_64-linux-gnu",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/local/lib/x86_64-linux-gnu",
    "/lib/aarch64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/local/lib/aarch64-linux-gnu",
    "/usr/local/nvidia/lib64",
    "/usr/local/nvidia/lib",
    "/lib64",
    "/usr/lib64",
    "/usr/local/lib64",
    "/lib",
    "/usr/lib",
    "/usr/local/lib",
    "/run/opengl-driver/lib",
];

const SOFTWARE_ICD_MARKERS: &[&str] = &["lvp", "lavapipe", "swiftshader"];
const VIRTUAL_DRM_DRIVERS: &[&str] = &["vgem", "vkms"];

static AUTO_VULKAN_DISABLED: AtomicBool = AtomicBool::new(false);

/// Permanently skip automatic headless `Vulkan` flag injection for the rest of
/// this process after a runtime `Vulkan` startup or `WebGL` probe failure.
pub(crate) fn disable_auto_vulkan_after_failure() {
    AUTO_VULKAN_DISABLED.store(true, Ordering::Release);
}

#[must_use]
pub(crate) fn is_auto_vulkan_disabled() -> bool {
    AUTO_VULKAN_DISABLED.load(Ordering::Acquire)
}

/// Apply Linux headless `Chromium` `WebGL` fallback and hardware `Vulkan`
/// switches when no conflicting caller override is present.
///
/// Returns `true` when automatic hardware `Vulkan` `ANGLE` switches were added
/// by this call.
pub(crate) fn prepare_chromium_extra_args(
    extra_args: &mut Vec<String>,
    headless: bool,
    allow_auto_vulkan: bool,
) -> bool {
    prepare_chromium_extra_args_with(
        extra_args,
        headless,
        allow_auto_vulkan && !is_auto_vulkan_disabled(),
        host_has_hardware_vulkan_gpu,
    )
}

fn prepare_chromium_extra_args_with(
    extra_args: &mut Vec<String>,
    headless: bool,
    allow_auto_vulkan: bool,
    has_hardware_vulkan_gpu: impl FnOnce() -> bool,
) -> bool {
    if headless && !extra_args.iter().any(|arg| conflicts_with_swiftshader_fallback(arg)) {
        ensure_switch(extra_args, "enable-unsafe-swiftshader", ALLOW_SWIFTSHADER);
    }
    if !headless || !allow_auto_vulkan {
        return false;
    }
    if extra_args.iter().any(|arg| conflicts_with_headless_vulkan(arg)) {
        return false;
    }
    if !has_hardware_vulkan_gpu() {
        return false;
    }
    extra_args.push("--use-gl=angle".to_string());
    extra_args.push("--use-angle=vulkan".to_string());
    ensure_enable_feature(extra_args, "Vulkan");
    ensure_switch(extra_args, "disable-vulkan-surface", "--disable-vulkan-surface");
    ensure_switch(extra_args, "ignore-gpu-blocklist", "--ignore-gpu-blocklist");
    true
}

fn option_name(argument: &str) -> Option<&str> {
    let option = argument
        .strip_prefix("--")
        .or_else(|| argument.strip_prefix('-'))
        .or_else(|| argument.strip_prefix('/'))?;
    Some(option.split(['=', ':']).next().unwrap_or(option))
}

fn option_value(argument: &str) -> Option<&str> {
    let option = argument
        .strip_prefix("--")
        .or_else(|| argument.strip_prefix('-'))
        .or_else(|| argument.strip_prefix('/'))?;
    option.split_once('=').map(|(_, value)| value)
}

fn conflicts_with_swiftshader_fallback(argument: &str) -> bool {
    option_name(argument).is_some_and(|name| name.eq_ignore_ascii_case("disable-gpu"))
}

fn conflicts_with_headless_vulkan(argument: &str) -> bool {
    let Some(name) = option_name(argument) else {
        return false;
    };
    if [
        "disable-gpu",
        "disable-gpu-compositing",
        "disable-vulkan",
        "headless",
        "ozone-platform",
        "use-angle",
        "use-gl",
    ]
    .iter()
    .any(|conflict| name.eq_ignore_ascii_case(conflict))
    {
        return true;
    }
    name.eq_ignore_ascii_case("disable-features")
        && option_value(argument).is_some_and(|features| {
            features.split(',').any(|feature| {
                let trimmed = feature.trim();
                ["Vulkan", "DefaultANGLEVulkan", "VulkanFromANGLE"]
                    .iter()
                    .any(|vulkan_feature| trimmed.eq_ignore_ascii_case(vulkan_feature))
            })
        })
}

fn ensure_enable_feature(extra_args: &mut Vec<String>, feature: &str) {
    if let Some(existing) = extra_args
        .iter_mut()
        .rev()
        .find(|arg| option_name(arg).is_some_and(|name| name.eq_ignore_ascii_case("enable-features")))
    {
        let current = option_value(existing).unwrap_or_default();
        if current.split(',').any(|item| item.trim().eq_ignore_ascii_case(feature)) {
            return;
        }
        if current.is_empty() {
            *existing = format!("--enable-features={feature}");
        } else {
            existing.push(',');
            existing.push_str(feature);
        }
        return;
    }
    extra_args.push(format!("--enable-features={feature}"));
}

fn ensure_switch(extra_args: &mut Vec<String>, switch_name: &str, switch: &str) {
    if !extra_args
        .iter()
        .any(|arg| option_name(arg).is_some_and(|name| name.eq_ignore_ascii_case(switch_name)))
    {
        extra_args.push(switch.to_string());
    }
}

fn host_has_hardware_vulkan_gpu() -> bool {
    if !has_accessible_hardware_gpu(Path::new("/dev"), Path::new("/sys/class/drm")) {
        return false;
    }
    let library_dirs = system_library_dirs(
        |key| std::env::var_os(key),
        DEFAULT_LIBRARY_DIRS,
        Path::new("/etc/ld.so.conf"),
        Path::new("/etc/ld.so.conf.d"),
    );
    has_hardware_vulkan_icd(|key| std::env::var_os(key), DEFAULT_VULKAN_ICD_DIRS, &library_dirs)
}

fn has_accessible_hardware_gpu(dev_root: &Path, drm_sysfs_root: &Path) -> bool {
    has_accessible_drm_render_node(&dev_root.join("dri"), drm_sysfs_root) || has_accessible_nvidia_device(dev_root)
}

fn has_accessible_drm_render_node(dri_dir: &Path, drm_sysfs_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dri_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_drm_render_node_name(name_str) || is_virtual_drm_node(drm_sysfs_root, name_str) {
            continue;
        }
        if can_open_read_write(&entry.path()) {
            return true;
        }
    }
    false
}

fn is_drm_render_node_name(name: &str) -> bool {
    name.strip_prefix("renderD")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_virtual_drm_node(drm_sysfs_root: &Path, render_name: &str) -> bool {
    let uevent = drm_sysfs_root.join(render_name).join("device").join("uevent");
    read_bounded_string(&uevent, MAX_ICD_MANIFEST_BYTES).is_some_and(|content| {
        content.lines().any(|line| {
            line.trim()
                .strip_prefix("DRIVER=")
                .is_some_and(|driver| VIRTUAL_DRM_DRIVERS.iter().any(|v| driver.eq_ignore_ascii_case(v)))
        })
    })
}

fn has_accessible_nvidia_device(dev_root: &Path) -> bool {
    if !can_open_read_write(&dev_root.join("nvidiactl")) {
        return false;
    }
    let Ok(entries) = fs::read_dir(dev_root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_name().to_str().is_some_and(|name| {
            name.strip_prefix("nvidia")
                .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        }) && can_open_read_write(&entry.path())
    })
}

fn can_open_read_write(path: &Path) -> bool {
    OpenOptions::new().read(true).write(true).open(path).is_ok()
}

fn system_library_dirs(
    environment: impl Fn(&str) -> Option<OsString>,
    default_dirs: &[&str],
    ld_so_conf: &Path,
    ld_so_conf_dir: &Path,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(ld_path) = environment("LD_LIBRARY_PATH").filter(|value| !value.is_empty()) {
        for dir in std::env::split_paths(&ld_path) {
            push_unique_dir(&mut dirs, dir);
        }
    }
    append_ld_conf_file(&mut dirs, ld_so_conf);
    if let Ok(entries) = fs::read_dir(ld_so_conf_dir) {
        let mut conf_files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("conf")))
            .collect();
        conf_files.sort();
        for conf_file in conf_files {
            append_ld_conf_file(&mut dirs, &conf_file);
        }
    }
    for dir in default_dirs {
        push_unique_dir(&mut dirs, PathBuf::from(dir));
    }
    dirs
}

fn append_ld_conf_file(dirs: &mut Vec<PathBuf>, conf_path: &Path) {
    let Some(content) = read_bounded_regular_file(conf_path, MAX_LD_CONF_BYTES) else {
        return;
    };
    for line in content.lines() {
        let trimmed = line.split('#').next().unwrap_or_default().trim();
        if trimmed.starts_with('/') {
            push_unique_dir(dirs, PathBuf::from(trimmed));
        }
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidate.as_os_str().is_empty() && !dirs.contains(&candidate) {
        dirs.push(candidate);
    }
}

fn has_hardware_vulkan_icd(
    environment: impl Fn(&str) -> Option<OsString>,
    default_dirs: &[&str],
    library_dirs: &[PathBuf],
) -> bool {
    if !library_exists_in_dirs(VULKAN_LOADER_SONAME, library_dirs) {
        return false;
    }
    let candidates = vulkan_icd_candidates(&environment, default_dirs);
    for candidate in candidates {
        if candidate.is_file() {
            if is_hardware_icd_manifest(&candidate, library_dirs) {
                return true;
            }
            continue;
        }
        let Ok(entries) = fs::read_dir(&candidate) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                && is_hardware_icd_manifest(&path, library_dirs)
            {
                return true;
            }
        }
    }
    false
}

fn vulkan_icd_candidates(environment: &impl Fn(&str) -> Option<OsString>, default_dirs: &[&str]) -> Vec<PathBuf> {
    let explicit = environment("VK_DRIVER_FILES")
        .filter(|value| !value.is_empty())
        .or_else(|| environment("VK_ICD_FILENAMES").filter(|value| !value.is_empty()));
    if let Some(raw) = explicit {
        return std::env::split_paths(&raw).collect();
    }
    let mut dirs = Vec::new();
    if let Some(xdg_config) = environment("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        push_unique_dir(&mut dirs, xdg_config.join("vulkan/icd.d"));
    } else if let Some(home) = environment("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        push_unique_dir(&mut dirs, home.join(".config/vulkan/icd.d"));
    }
    for dir in default_dirs {
        push_unique_dir(&mut dirs, PathBuf::from(dir));
    }
    if let Some(xdg_data_home) = environment("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        push_unique_dir(&mut dirs, xdg_data_home.join("vulkan/icd.d"));
    }
    if let Some(xdg_data_dirs) = environment("XDG_DATA_DIRS").filter(|value| !value.is_empty()) {
        for dir in std::env::split_paths(&xdg_data_dirs) {
            if dir.is_absolute() {
                push_unique_dir(&mut dirs, dir.join("vulkan/icd.d"));
            }
        }
    }
    dirs
}

fn is_hardware_icd_manifest(path: &Path, library_dirs: &[PathBuf]) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_software_icd_name)
    {
        return false;
    }
    let Some(content) = read_bounded_regular_file(path, MAX_ICD_MANIFEST_BYTES) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    let Some(library_path) = parsed.pointer("/ICD/library_path").and_then(serde_json::Value::as_str) else {
        return false;
    };
    if library_path.is_empty() || is_software_icd_name(library_path) {
        return false;
    }
    icd_library_resolves(path, library_path, library_dirs)
}

fn icd_library_resolves(manifest_path: &Path, library_path: &str, library_dirs: &[PathBuf]) -> bool {
    if library_path.to_ascii_lowercase().contains("libglx_") && !library_exists_in_dirs("libGLX.so.0", library_dirs) {
        return false;
    }
    let lib = Path::new(library_path);
    if lib.is_absolute() {
        return is_regular_file(lib);
    }
    if library_path.contains('/') {
        return manifest_path
            .parent()
            .is_some_and(|parent| is_regular_file(&parent.join(lib)));
    }
    library_exists_in_dirs(library_path, library_dirs)
}

fn library_exists_in_dirs(soname: &str, library_dirs: &[PathBuf]) -> bool {
    library_dirs.iter().any(|dir| is_regular_file(&dir.join(soname)))
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    read_bounded_string(path, max_bytes)
}

fn read_bounded_string(path: &Path, max_bytes: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes).ok()?;
    if u64::try_from(bytes.len()).map_or(true, |len| len > max_bytes) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn is_software_icd_name(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    SOFTWARE_ICD_MARKERS.iter().any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn headless_chromium_gets_vulkan_angle_and_swiftshader_fallback_when_gpu_is_available() {
        let mut args = vec!["--lang=en-US".to_string()];
        let injected = prepare_chromium_extra_args_with(&mut args, true, true, || true);
        assert!(injected);
        assert_eq!(
            args,
            [
                "--lang=en-US",
                "--enable-unsafe-swiftshader",
                "--use-gl=angle",
                "--use-angle=vulkan",
                "--enable-features=Vulkan",
                "--disable-vulkan-surface",
                "--ignore-gpu-blocklist",
            ]
        );

        // Existing --enable-unsafe-swiftshader and --ignore-gpu-blocklist are not duplicated.
        let mut preseeded = vec![
            "--lang=en-US".to_string(),
            "--enable-unsafe-swiftshader".to_string(),
            "--ignore-gpu-blocklist".to_string(),
        ];
        assert!(prepare_chromium_extra_args_with(&mut preseeded, true, true, || true));
        assert_eq!(
            preseeded
                .iter()
                .filter(|arg| *arg == "--enable-unsafe-swiftshader")
                .count(),
            1
        );
        assert_eq!(
            preseeded.iter().filter(|arg| *arg == "--ignore-gpu-blocklist").count(),
            1
        );
        assert!(preseeded.iter().any(|arg| arg == "--use-angle=vulkan"));

        // Applying a second time is a no-op because --use-gl/--use-angle are present.
        let snapshot = args.clone();
        assert!(!prepare_chromium_extra_args_with(&mut args, true, true, || true));
        assert_eq!(args, snapshot);
    }

    #[test]
    fn gpu_less_or_fallback_launches_keep_swiftshader_without_vulkan_flags() {
        let mut no_gpu = vec!["--lang=en-US".to_string()];
        assert!(!prepare_chromium_extra_args_with(&mut no_gpu, true, true, || false));
        assert_eq!(no_gpu, ["--lang=en-US", "--enable-unsafe-swiftshader"]);

        let mut fallback = vec!["--lang=en-US".to_string()];
        assert!(!prepare_chromium_extra_args_with(&mut fallback, true, false, || {
            panic!("fallback mode must not probe hardware GPU")
        }));
        assert_eq!(fallback, ["--lang=en-US", "--enable-unsafe-swiftshader"]);

        let mut headed = vec!["--ozone-platform=x11".to_string()];
        assert!(!prepare_chromium_extra_args_with(&mut headed, false, true, || {
            panic!("headed launch must not probe headless GPU")
        }));
        assert_eq!(headed, ["--ozone-platform=x11"]);
    }

    #[test]
    fn explicit_gpu_or_vulkan_extra_args_suppress_auto_injection() {
        for conflict in [
            "--disable-gpu",
            "--disable-gpu-compositing",
            "--use-gl=swiftshader",
            "--use-angle=gl",
            "--ozone-platform=x11",
            "--disable-vulkan",
            "--headless=old",
            "--disable-features=TranslateUI,Vulkan",
            "--disable-features=VulkanFromANGLE",
        ] {
            let mut args = vec!["--lang=en-US".to_string(), conflict.to_string()];
            let injected =
                prepare_chromium_extra_args_with(&mut args, true, true, || panic!("{conflict} must not probe"));
            assert!(!injected, "{conflict} must suppress auto Vulkan");
            assert!(!args.iter().any(|arg| arg == "--use-angle=vulkan"));
            if conflict == "--disable-gpu" {
                assert!(
                    !args.iter().any(|arg| arg == "--enable-unsafe-swiftshader"),
                    "--disable-gpu must not add swiftshader"
                );
            }
        }
    }

    #[test]
    fn existing_enable_features_merges_vulkan_without_duplicating_switch() {
        let mut args = vec!["--enable-features=VaapiVideoDecoder".to_string()];
        assert!(prepare_chromium_extra_args_with(&mut args, true, true, || true));
        assert_eq!(
            args.iter()
                .filter(|arg| arg.starts_with("--enable-features"))
                .collect::<Vec<_>>(),
            ["--enable-features=VaapiVideoDecoder,Vulkan"]
        );

        let mut already_vulkan = vec!["--enable-features=Vulkan,VaapiVideoDecoder".to_string()];
        assert!(prepare_chromium_extra_args_with(
            &mut already_vulkan,
            true,
            true,
            || true
        ));
        assert_eq!(
            already_vulkan
                .iter()
                .filter(|arg| arg.starts_with("--enable-features"))
                .collect::<Vec<_>>(),
            ["--enable-features=Vulkan,VaapiVideoDecoder"]
        );
    }

    #[test]
    fn hardware_gpu_node_detection_skips_virtual_drm_and_accepts_render_or_nvidia_nodes() {
        let root = tempfile::tempdir().expect("tempdir");
        let dev = root.path().join("dev");
        let dri = dev.join("dri");
        let sys = root.path().join("sys");
        fs::create_dir_all(&dri).expect("dri");
        fs::create_dir_all(sys.join("renderD128/device")).expect("vgem sysfs");
        fs::create_dir_all(sys.join("renderD129/device")).expect("vkms sysfs");

        fs::write(dri.join("renderD128"), b"").expect("vgem node");
        fs::write(sys.join("renderD128/device/uevent"), "DRIVER=vgem\n").expect("vgem uevent");
        fs::write(dri.join("renderD129"), b"").expect("vkms node");
        fs::write(sys.join("renderD129/device/uevent"), "DRIVER=vkms\n").expect("vkms uevent");
        assert!(!has_accessible_hardware_gpu(&dev, &sys));

        fs::write(dri.join("renderD130"), b"").expect("hw node");
        fs::create_dir_all(sys.join("renderD130/device")).expect("hw sysfs");
        fs::write(sys.join("renderD130/device/uevent"), "DRIVER=nvidia-drm\n").expect("hw uevent");
        assert!(has_accessible_hardware_gpu(&dev, &sys));

        let nvidia_dev = root.path().join("nvidia_dev");
        fs::create_dir_all(&nvidia_dev).expect("nvidia_dev");
        fs::write(nvidia_dev.join("nvidiactl"), b"").expect("nvidiactl");
        assert!(!has_accessible_hardware_gpu(&nvidia_dev, &sys));
        fs::write(nvidia_dev.join("nvidia0"), b"").expect("nvidia0");
        assert!(has_accessible_hardware_gpu(&nvidia_dev, &sys));
    }

    #[test]
    fn vulkan_icd_detection_verifies_loader_soname_relative_and_absolute_libraries() {
        let root = tempfile::tempdir().expect("tempdir");
        let icd_dir = root.path().join("icd.d");
        let lib_dir = root.path().join("lib");
        fs::create_dir_all(&icd_dir).expect("icd.d");
        fs::create_dir_all(&lib_dir).expect("lib");
        let dir_str = icd_dir.to_string_lossy().to_string();
        let lib_dirs = vec![lib_dir.clone()];

        fs::write(
            icd_dir.join("nvidia_icd.json"),
            r#"{"ICD":{"api_version":"1.3.277","library_path":"libGLX_nvidia.so.0"}}"#,
        )
        .expect("nvidia icd");

        // Without libvulkan.so.1, Vulkan cannot load any ICD.
        assert!(!has_hardware_vulkan_icd(|_| None, &[dir_str.as_str()], &lib_dirs));

        // With libvulkan.so.1 present, a dangling bare SONAME is still rejected.
        fs::write(lib_dir.join("libvulkan.so.1"), b"").expect("libvulkan.so.1");
        assert!(!has_hardware_vulkan_icd(|_| None, &[dir_str.as_str()], &lib_dirs));

        // Software ICD alone is rejected even if its library exists.
        fs::remove_file(icd_dir.join("nvidia_icd.json")).expect("remove nvidia icd");
        fs::write(lib_dir.join("libvulkan_lvp.so"), b"").expect("lvp so");
        fs::write(
            icd_dir.join("lvp_icd.x86_64.json"),
            r#"{"ICD":{"api_version":"1.4.0","library_path":"libvulkan_lvp.so"}}"#,
        )
        .expect("lvp icd");
        assert!(!has_hardware_vulkan_icd(|_| None, &[dir_str.as_str()], &lib_dirs));

        // Dangling absolute library path is rejected.
        fs::write(
            icd_dir.join("broken_icd.json"),
            r#"{"ICD":{"api_version":"1.3.0","library_path":"/nonexistent/libvulkan_hw.so"}}"#,
        )
        .expect("broken icd");
        assert!(!has_hardware_vulkan_icd(|_| None, &[dir_str.as_str()], &lib_dirs));

        // Resolved bare SONAME for NVIDIA GLX-backed ICD also requires libGLX.so.0.
        fs::write(lib_dir.join("libGLX_nvidia.so.0"), b"").expect("libGLX_nvidia.so.0");
        fs::write(
            icd_dir.join("nvidia_icd.json"),
            r#"{"ICD":{"api_version":"1.3.277","library_path":"libGLX_nvidia.so.0"}}"#,
        )
        .expect("nvidia icd");
        assert!(!has_hardware_vulkan_icd(|_| None, &[dir_str.as_str()], &lib_dirs));
        fs::write(lib_dir.join("libGLX.so.0"), b"").expect("libGLX.so.0");
        assert!(has_hardware_vulkan_icd(|_| None, &[dir_str.as_str()], &lib_dirs));

        // Explicit VK_DRIVER_FILES pointing to nonexistent manifest overrides defaults.
        assert!(!has_hardware_vulkan_icd(
            |key| (key == "VK_DRIVER_FILES").then(|| OsString::from("/nonexistent/icd.json")),
            &[dir_str.as_str()],
            &lib_dirs,
        ));

        // Relative ./library.so resolves against the manifest parent directory.
        let rel_dir = root.path().join("rel_icd");
        fs::create_dir_all(&rel_dir).expect("rel_icd");
        fs::write(rel_dir.join("libvulkan_intel.so"), b"").expect("intel so");
        let rel_manifest = rel_dir.join("intel_icd.json");
        fs::write(
            &rel_manifest,
            r#"{"ICD":{"api_version":"1.3.0","library_path":"./libvulkan_intel.so"}}"#,
        )
        .expect("intel icd");
        assert!(has_hardware_vulkan_icd(
            |key| (key == "VK_ICD_FILENAMES").then(|| rel_manifest.as_os_str().to_os_string()),
            &[],
            &lib_dirs,
        ));
    }

    #[test]
    fn ld_so_conf_directories_are_included_for_soname_lookup() {
        let root = tempfile::tempdir().expect("tempdir");
        let conf = root.path().join("ld.so.conf");
        let conf_d = root.path().join("ld.so.conf.d");
        let nvidia_lib = root.path().join("nvidia/lib64");
        fs::create_dir_all(&conf_d).expect("conf.d");
        fs::create_dir_all(&nvidia_lib).expect("nvidia lib");
        fs::write(&conf, "# top comment\ninclude /etc/ld.so.conf.d/*.conf\n").expect("ld.so.conf");
        fs::write(
            conf_d.join("00-nvidia.conf"),
            format!("# container mount\n{}\n", nvidia_lib.display()),
        )
        .expect("nvidia.conf");

        let dirs = system_library_dirs(|_| None, &[], &conf, &conf_d);
        assert_eq!(dirs, [nvidia_lib]);
    }

    #[test]
    fn named_pipe_manifest_path_is_rejected_without_blocking() {
        let root = tempfile::tempdir().expect("tempdir");
        let lib_dir = root.path().join("lib");
        fs::create_dir_all(&lib_dir).expect("lib");
        fs::write(lib_dir.join("libvulkan.so.1"), b"").expect("libvulkan.so.1");
        let fifo = root.path().join("fifo_icd.json");
        let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(status.success(), "mkfifo failed");

        let started = std::time::Instant::now();
        let detected = has_hardware_vulkan_icd(
            |key| (key == "VK_DRIVER_FILES").then(|| fifo.as_os_str().to_os_string()),
            &[],
            &[lib_dir],
        );
        assert!(!detected);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
