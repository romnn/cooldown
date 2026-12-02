//! Grant the resolver a writable copy and cache while leaving reads and networking available.

std::cfg_select! {
    target_os = "linux" => {
        mod linux;
        use linux as platform;
    }
    target_os = "macos" => {
        mod macos;
        use macos as platform;
    }
    _ => {
        mod unsupported;
        use unsupported as platform;
    }
}

pub(in crate::yarn) use platform::available;
pub(super) use platform::command;

const UNCONFINED: &str =
    "cooldown lands Yarn Classic versions only where it can confine Yarn's writes";

pub(super) fn is_launcher_notice(line: &str) -> bool {
    cfg!(target_os = "macos")
        && line == "WARNING: sandbox-exec is deprecated. Consider adopting the App Sandbox instead."
}
