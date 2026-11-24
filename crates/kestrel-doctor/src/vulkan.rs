//! Vulkan drivers, and H.265 encode through Vulkan Video on each GPU.

use std::ffi::{CStr, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use ash::vk::{self, TaggedStructure as _, native};
use kestrel_encode::REQUIRED_DEVICE_EXTENSIONS;

use crate::{Check, Environment};

const ICD_ID: &str = "vulkan";
const ENCODE_ID: &str = "h265-encode";
const ICD_TITLE: &str = "Vulkan";

const DRIVER_FIX: &str =
    "Install the Vulkan driver for the GPU: Mesa's RADV for AMD, or the NVIDIA driver.";
const ENCODE_FIX: &str = "Use a Mesa or NVIDIA driver with H.265 Vulkan Video encode; some \
                          distributions build Mesa without H.265 (video-codecs=all_free).";

/// What one GPU supports.
struct Gpu {
    name: String,
    driver: String,
    discrete: bool,
    /// Why it cannot encode H.265 Main, or `None` if it can.
    encode_problem: Option<String>,
}

/// The Vulkan check, then one H.265 check per GPU.
pub fn checks(environment: &Environment) -> Vec<Check> {
    let manifests = icd_manifests(environment);
    let gpus = match gpus() {
        Ok(gpus) => gpus,
        Err(reason) => return vec![Check::fail(ICD_ID, ICD_TITLE, reason, DRIVER_FIX)],
    };
    let mut checks = vec![driver_check(&manifests, &gpus)];
    checks.extend(encode_checks(&gpus));
    checks
}

/// One check per GPU. The session streams from the first discrete GPU that
/// encodes, else the first that does (`kestrel-session`'s `vulkan.rs`), so
/// a GPU that cannot encode fails only when none can.
fn encode_checks(gpus: &[Gpu]) -> Vec<Check> {
    let encoders = || {
        gpus.iter()
            .enumerate()
            .filter(|(_, gpu)| gpu.encode_problem.is_none())
    };
    let used = encoders()
        .find(|(_, gpu)| gpu.discrete)
        .or_else(|| encoders().next())
        .map(|(index, _)| index);
    gpus.iter()
        .enumerate()
        .map(|(index, gpu)| {
            let title = format!("H.265 encode on {}", gpu.name);
            match (&gpu.encode_problem, used) {
                (None, Some(used)) if used == index => Check::pass(
                    ENCODE_ID,
                    title,
                    format!(
                        "{} encodes H.265 Main; kestrel-session picks this GPU",
                        gpu.driver
                    ),
                ),
                (None, _) => Check::pass(
                    ENCODE_ID,
                    title,
                    format!("{} encodes H.265 Main", gpu.driver),
                ),
                (Some(problem), Some(_)) => Check::pass(
                    ENCODE_ID,
                    title,
                    format!("not used for streaming: {problem}"),
                ),
                (Some(problem), None) => Check::fail(ENCODE_ID, title, problem.clone(), ENCODE_FIX),
            }
        })
        .collect()
}

fn driver_check(manifests: &[PathBuf], gpus: &[Gpu]) -> Check {
    let files = match manifests.len() {
        0 => "no ICD manifests found".to_owned(),
        1 => "1 ICD manifest".to_owned(),
        count => format!("{count} ICD manifests"),
    };
    if gpus.is_empty() {
        return Check::fail(
            ICD_ID,
            ICD_TITLE,
            format!("{files}; the loader found no GPU, only software renderers"),
            DRIVER_FIX,
        );
    }
    let names: Vec<String> = gpus
        .iter()
        .map(|gpu| format!("{} on {}", gpu.name, gpu.driver))
        .collect();
    Check::pass(ICD_ID, ICD_TITLE, format!("{files}; {}", names.join(", ")))
}

/// ICD manifests where the Vulkan loader looks for them, or those that
/// `VK_DRIVER_FILES` names.
fn icd_manifests(environment: &Environment) -> Vec<PathBuf> {
    if let Some(files) = &environment.vk_driver_files {
        return std::env::split_paths(files)
            .flat_map(|path| json_files(&path))
            .collect();
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    dirs.extend(environment.config_home());
    dirs.extend(environment.config_dirs());
    dirs.push("/etc".into());
    dirs.extend(environment.data_home());
    dirs.extend(environment.data_dirs());
    // NixOS links the drivers of the running system here.
    dirs.push("/run/opengl-driver/share".into());
    let mut manifests: Vec<PathBuf> = dirs
        .iter()
        .flat_map(|dir| json_files(&dir.join("vulkan/icd.d")))
        .collect();
    manifests.sort();
    manifests.dedup();
    manifests
}

fn json_files(path: &Path) -> Vec<PathBuf> {
    if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        return vec![path.to_owned()];
    }
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    files.sort();
    files
}

/// The GPUs the Vulkan loader finds; CPU renderers are left out.
fn gpus() -> Result<Vec<Gpu>, String> {
    // SAFETY: loads the system Vulkan loader.
    let entry = unsafe { ash::Entry::load() }
        .map_err(|error| format!("cannot load the Vulkan loader, libvulkan.so.1: {error}"))?;
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"kestrel doctor")
        .api_version(vk::API_VERSION_1_3);
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    // SAFETY: `create_info` and what it points to live until the call returns.
    let instance = unsafe { entry.create_instance(&create_info, None) }
        .map_err(|error| format!("cannot create a Vulkan instance: {error}"))?;
    let video = ash::khr::video_queue::Instance::load(&entry, &instance);
    // SAFETY: `instance` is live.
    let gpus = unsafe { instance.enumerate_physical_devices() }
        .map_err(|error| format!("cannot list the Vulkan devices: {error}"))
        .map(|handles| {
            handles
                .into_iter()
                .filter_map(|handle| gpu(&instance, &video, handle))
                .collect()
        });
    // SAFETY: nothing created from the instance is still alive.
    unsafe { instance.destroy_instance(None) };
    gpus
}

fn gpu(
    instance: &ash::Instance,
    video: &ash::khr::video_queue::Instance,
    handle: vk::PhysicalDevice,
) -> Option<Gpu> {
    let mut driver = vk::PhysicalDeviceDriverProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push(&mut driver);
    // SAFETY: `handle` was enumerated from `instance`, which asked for Vulkan
    // 1.3, so `VkPhysicalDeviceDriverProperties` is defined.
    unsafe { instance.get_physical_device_properties2(handle, &mut properties) };
    let properties = properties.properties;
    if properties.device_type == vk::PhysicalDeviceType::CPU {
        return None;
    }
    let name = c_string(properties.device_name_as_c_str());
    let driver = match c_string(driver.driver_info_as_c_str()) {
        info if info.is_empty() => c_string(driver.driver_name_as_c_str()),
        info => format!("{} {info}", c_string(driver.driver_name_as_c_str())),
    };
    let encode_problem = encode_problem(instance, video, handle).err();
    Some(Gpu {
        name,
        driver,
        discrete: properties.device_type == vk::PhysicalDeviceType::DISCRETE_GPU,
        encode_problem,
    })
}

/// Checks the extensions, a queue that encodes H.265, and the H.265 Main
/// 8-bit 4:2:0 profile the encoder uses.
fn encode_problem(
    instance: &ash::Instance,
    video: &ash::khr::video_queue::Instance,
    handle: vk::PhysicalDevice,
) -> Result<(), String> {
    // SAFETY: `handle` was enumerated from `instance`.
    let extensions = unsafe { instance.enumerate_device_extension_properties(handle) }
        .map_err(|error| format!("cannot list its extensions: {error}"))?;
    let missing: Vec<String> = REQUIRED_DEVICE_EXTENSIONS
        .iter()
        .filter(|name| {
            !extensions
                .iter()
                .any(|extension| extension.extension_name_as_c_str() == Ok(**name))
        })
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    if !missing.is_empty() {
        return Err(format!("the driver lacks {}", missing.join(", ")));
    }
    if !has_encode_queue(instance, handle) {
        return Err("no queue family encodes H.265".into());
    }
    profile_supported(video, handle)
        .map_err(|result| format!("H.265 Main 8-bit 4:2:0 encode is not supported ({result})"))
}

fn has_encode_queue(instance: &ash::Instance, handle: vk::PhysicalDevice) -> bool {
    // SAFETY: `handle` was enumerated from `instance`.
    let count = unsafe { instance.get_physical_device_queue_family_properties2_len(handle) };
    let mut video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
    let mut families: Vec<_> = video
        .iter_mut()
        .map(|video| vk::QueueFamilyProperties2::default().push(video))
        .collect();
    // SAFETY: the device has VK_KHR_video_queue, which defines the chained
    // structure.
    unsafe { instance.get_physical_device_queue_family_properties2(handle, &mut families) };
    let flags: Vec<_> = families
        .iter()
        .map(|family| family.queue_family_properties.queue_flags)
        .collect();
    drop(families);
    flags.iter().zip(&video).any(|(flags, video)| {
        flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR)
            && video
                .video_codec_operations
                .contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H265)
    })
}

/// The profile of `kestrel-encode`, as its `caps.rs` sets it up.
fn profile_supported(
    video: &ash::khr::video_queue::Instance,
    handle: vk::PhysicalDevice,
) -> Result<(), vk::Result> {
    let mut usage = vk::VideoEncodeUsageInfoKHR::default()
        .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
        .video_content_hints(vk::VideoEncodeContentFlagsKHR::RENDERED)
        .tuning_mode(vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY);
    let mut h265 = vk::VideoEncodeH265ProfileInfoKHR::default()
        .std_profile_idc(native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN);
    h265.p_next = ptr::from_mut(&mut usage).cast::<c_void>();
    let mut profile = vk::VideoProfileInfoKHR::default()
        .video_codec_operation(vk::VideoCodecOperationFlagsKHR::ENCODE_H265)
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8);
    profile.p_next = ptr::from_mut(&mut h265).cast::<c_void>();

    let mut h265_capabilities = vk::VideoEncodeH265CapabilitiesKHR::default();
    let mut encode_capabilities = vk::VideoEncodeCapabilitiesKHR::default();
    let mut capabilities = vk::VideoCapabilitiesKHR::default()
        .push(&mut encode_capabilities)
        .push(&mut h265_capabilities);
    // SAFETY: the device has the video encode extensions; the profile and
    // output chains point to live structures.
    unsafe { video.get_physical_device_video_capabilities(handle, &profile, &mut capabilities) }
}

fn c_string<E>(value: Result<&CStr, E>) -> String {
    value.map_or_default(|value| value.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Status;

    fn gpu(name: &str, discrete: bool, encode_problem: Option<&str>) -> Gpu {
        Gpu {
            name: name.into(),
            driver: "radv Mesa 26.3.1".into(),
            discrete,
            encode_problem: encode_problem.map(str::to_owned),
        }
    }

    #[test]
    fn a_gpu_that_cannot_encode_fails_only_when_none_can() {
        let gpus = [
            gpu("iGPU", false, None),
            gpu("dGPU", true, None),
            gpu(
                "old",
                true,
                Some("the driver lacks VK_KHR_video_encode_h265"),
            ),
        ];
        let checks = encode_checks(&gpus);
        let reasons: Vec<_> = checks.iter().map(|check| check.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "radv Mesa 26.3.1 encodes H.265 Main",
                "radv Mesa 26.3.1 encodes H.265 Main; kestrel-session picks this GPU",
                "not used for streaming: the driver lacks VK_KHR_video_encode_h265",
            ]
        );
        assert!(checks.iter().all(|check| check.status == Status::Pass));
        let checks = encode_checks(&gpus[2..]);
        assert_eq!(checks[0].status, Status::Fail);
        assert_eq!(checks[0].fix, ENCODE_FIX);
    }

    #[test]
    fn the_driver_check_names_the_manifests_and_gpus() {
        let manifests = [
            PathBuf::from("/usr/share/vulkan/icd.d/radeon_icd.x86_64.json"),
            PathBuf::from("/usr/share/vulkan/icd.d/lvp_icd.x86_64.json"),
        ];
        let check = driver_check(&manifests, &[gpu("RX 9070 XT", true, None)]);
        assert_eq!(check.status, Status::Pass);
        assert_eq!(
            check.reason,
            "2 ICD manifests; RX 9070 XT on radv Mesa 26.3.1"
        );
        let check = driver_check(&[], &[]);
        assert_eq!(check.status, Status::Fail);
        assert!(check.reason.starts_with("no ICD manifests found;"));
    }

    #[test]
    fn manifests_come_from_the_xdg_directories() {
        let dir = tempfile::tempdir().unwrap();
        let icd = dir.path().join("share/vulkan/icd.d");
        fs::create_dir_all(&icd).unwrap();
        fs::write(icd.join("radeon_icd.json"), "{}").unwrap();
        fs::write(icd.join("notes.txt"), "").unwrap();
        let environment = Environment {
            xdg_data_dirs: Some(dir.path().join("share").into()),
            ..Environment::default()
        };
        assert!(icd_manifests(&environment).contains(&icd.join("radeon_icd.json")));
        let named = Environment {
            vk_driver_files: Some(icd.join("radeon_icd.json").into()),
            ..Environment::default()
        };
        assert_eq!(icd_manifests(&named), [icd.join("radeon_icd.json")]);
    }
}
