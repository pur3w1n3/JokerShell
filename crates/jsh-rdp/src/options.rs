//! Per-connection RDP options (security / clipboard / cancellation).
//!
//! `RdpConnectOptions::default()` reads the legacy environment variables so
//! existing deployments keep working unchanged, while UI/runtime callers can
//! pass explicit per-profile options through
//! [`crate::client::run_client_with_options`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Connection-profile `ProtocolOptions.extra` keys understood by
/// [`RdpConnectOptions::from_protocol_options`]. Runtime/UI should write these
/// keys (or call the setters on the options struct) instead of relying on
/// hidden process environment variables.
pub const PROFILE_OPTION_TLS_CERT_POLICY: &str = "rdp_tls_cert_policy";
pub const PROFILE_OPTION_TLS_MIN: &str = "rdp_tls_min";
pub const PROFILE_OPTION_ALLOW_STANDARD_SECURITY: &str = "rdp_allow_standard_security";
pub const PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES: &str = "rdp_allow_remote_clipboard_files";
pub const PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES: &str = "rdp_clipboard_max_total_bytes";
pub const PROFILE_OPTION_CLIPBOARD_MAX_BATCHES: &str = "rdp_clipboard_max_batches";
pub const PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS: &str = "rdp_reactivation_timeout_secs";

/// Environment variable names kept for backwards compatibility with
/// [`RdpConnectOptions::default`].
pub const ENV_ALLOW_INSECURE_TLS: &str = "JSH_RDP_ALLOW_INSECURE_TLS";
pub const ENV_TLS_MIN: &str = "RDP_TLS_MIN";
pub const ENV_ALLOW_STANDARD_SECURITY: &str = "JSH_RDP_ALLOW_STANDARD_SECURITY";
pub const ENV_ALLOW_REMOTE_CLIPBOARD_FILES: &str = "JSH_RDP_ALLOW_REMOTE_CLIPBOARD_FILES";
pub const ENV_CLIPBOARD_MAX_TOTAL_BYTES: &str = "JSH_RDP_CLIPBOARD_MAX_TOTAL_BYTES";
pub const ENV_CLIPBOARD_MAX_BATCHES: &str = "JSH_RDP_CLIPBOARD_MAX_BATCHES";
pub const ENV_CLIPBOARD_QUOTA_WINDOW_SECS: &str = "JSH_RDP_CLIPBOARD_QUOTA_WINDOW_SECS";

/// TLS server-certificate verification policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RdpTlsCertPolicy {
    /// Strictly validate the certificate chain against system roots and match
    /// the hostname (default).
    #[default]
    SystemRoots,
    /// Accept self-signed / untrusted certificates and skip hostname
    /// validation. Insecure, explicit opt-in only (e.g. trusted test lab).
    AcceptInvalid,
}

impl RdpTlsCertPolicy {
    /// Parse a profile/UI string (`systemRoots` / `acceptInvalid`).
    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace(['_', '-'], "");
        match normalized.as_str() {
            "systemroots" | "strict" | "default" => Some(Self::SystemRoots),
            "acceptinvalid" | "acceptinvalidcerts" | "insecure" => Some(Self::AcceptInvalid),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SystemRoots => "systemRoots",
            Self::AcceptInvalid => "acceptInvalid",
        }
    }
}

/// Minimum TLS protocol version. Honored independently of certificate trust
/// so legacy servers (TLS 1.0/1.1) can be enabled without disabling cert
/// verification, and modern servers can stay on TLS 1.2/1.3 with self-signed
/// certificates in a lab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RdpTlsMinVersion {
    Tls10,
    Tls11,
    #[default]
    Tls12,
    Tls13,
}

impl RdpTlsMinVersion {
    /// Parse `1.0` / `1.1` / `1.2` / `1.3` (also accepts `TLS1.2` spellings).
    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        let normalized = normalized
            .strip_prefix("tlsv")
            .or_else(|| normalized.strip_prefix("tls"))
            .unwrap_or(&normalized);
        match normalized {
            "1.0" | "10" => Some(Self::Tls10),
            "1.1" | "11" => Some(Self::Tls11),
            "1.2" | "12" => Some(Self::Tls12),
            "1.3" | "13" => Some(Self::Tls13),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tls10 => "1.0",
            Self::Tls11 => "1.1",
            Self::Tls12 => "1.2",
            Self::Tls13 => "1.3",
        }
    }
}

/// Remote clipboard file-transfer limits and opt-in flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdpClipboardOptions {
    /// Allow remote → local file clipboard transfers (auto-download when the
    /// remote copies files). Off by default; runtime/UI should expose this as a
    /// per-profile option and pass it here.
    pub allow_remote_files: bool,
    /// Bytes received from remote clipboard files within one quota window.
    pub max_total_transfer_bytes: u64,
    /// Remote clipboard file batches within one quota window.
    pub max_batches: u32,
    /// Reset window for the two quotas above. `None` = connection-wide limit.
    /// Defaults to one hour so long sessions recover instead of permanently
    /// stopping file copies.
    pub quota_window: Option<Duration>,
}

impl RdpClipboardOptions {
    /// 4 GiB per quota window (previously 256 MiB connection-wide, which
    /// silently broke long sessions).
    pub const DEFAULT_MAX_TOTAL_TRANSFER_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    /// 256 batches per quota window (previously 16 connection-wide).
    pub const DEFAULT_MAX_BATCHES: u32 = 256;
    /// Default quota window: 1 hour.
    pub const DEFAULT_QUOTA_WINDOW: Duration = Duration::from_secs(60 * 60);

    fn from_env_lookup(get: &impl Fn(&str) -> Option<String>) -> Self {
        let allow_remote_files = get(ENV_ALLOW_REMOTE_CLIPBOARD_FILES)
            .as_deref()
            .and_then(parse_bool)
            .unwrap_or(false);
        let max_total_transfer_bytes = get(ENV_CLIPBOARD_MAX_TOTAL_BYTES)
            .as_deref()
            .and_then(parse_positive_u64)
            .unwrap_or(Self::DEFAULT_MAX_TOTAL_TRANSFER_BYTES);
        let max_batches = get(ENV_CLIPBOARD_MAX_BATCHES)
            .as_deref()
            .and_then(parse_positive_u32)
            .unwrap_or(Self::DEFAULT_MAX_BATCHES);
        let quota_window = match get(ENV_CLIPBOARD_QUOTA_WINDOW_SECS)
            .as_deref()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None => Some(Self::DEFAULT_QUOTA_WINDOW),
        };
        Self {
            allow_remote_files,
            max_total_transfer_bytes,
            max_batches,
            quota_window,
        }
    }
}

impl Default for RdpClipboardOptions {
    fn default() -> Self {
        Self::from_env_lookup(&|key| std::env::var(key).ok())
    }
}

/// Per-connection cancellation token. Runtime should create one, pass it in
/// [`RdpConnectOptions::cancel_token`], and call [`Self::cancel`] from its
/// close path. This is reliable even when the bounded input channel is full
/// and `RdpInput::Close` cannot be queued.
#[derive(Debug, Clone, Default)]
pub struct RdpCancelToken {
    cancelled: Arc<AtomicBool>,
}

impl RdpCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Per-connection RDP options. Pass to
/// [`crate::client::run_client_with_options`].
#[derive(Debug, Clone)]
pub struct RdpConnectOptions {
    /// TLS certificate verification policy (default: strict system roots).
    pub tls_cert_policy: RdpTlsCertPolicy,
    /// Minimum TLS version (default: TLS 1.2; independent of cert trust).
    pub min_tls_version: RdpTlsMinVersion,
    /// Allow falling back to legacy Standard RDP Security (PROTOCOL_RDP)
    /// when the server rejects enhanced security. Default: false.
    pub allow_standard_security_fallback: bool,
    /// Remote clipboard file transfer settings.
    pub clipboard: RdpClipboardOptions,
    /// Overall timeout for the Deactivation-Reactivation sequence.
    pub reactivation_timeout: Duration,
    /// Optional external cancellation token (reliable close path).
    pub cancel_token: Option<RdpCancelToken>,
}

impl RdpConnectOptions {
    /// Default overall timeout for Deactivation-Reactivation.
    pub const DEFAULT_REACTIVATION_TIMEOUT: Duration = Duration::from_secs(30);

    fn from_env_lookup(get: &impl Fn(&str) -> Option<String>) -> Self {
        let tls_cert_policy = get(ENV_ALLOW_INSECURE_TLS)
            .as_deref()
            .and_then(parse_bool)
            .unwrap_or(false)
            .then_some(RdpTlsCertPolicy::AcceptInvalid)
            .unwrap_or_default();
        let min_tls_version = get(ENV_TLS_MIN)
            .as_deref()
            .and_then(RdpTlsMinVersion::parse)
            .unwrap_or_default();
        let allow_standard_security_fallback = get(ENV_ALLOW_STANDARD_SECURITY)
            .as_deref()
            .and_then(parse_bool)
            .unwrap_or(false);
        Self {
            tls_cert_policy,
            min_tls_version,
            allow_standard_security_fallback,
            clipboard: RdpClipboardOptions::from_env_lookup(get),
            reactivation_timeout: Self::DEFAULT_REACTIVATION_TIMEOUT,
            cancel_token: None,
        }
    }

    /// Build options from a profile's `ProtocolOptions.extra` map, falling back
    /// to legacy environment variables for unset keys.
    pub fn from_protocol_options(options: &jsh_core::ProtocolOptions) -> Self {
        let mut resolved = Self::default();
        let extra = &options.extra;
        if let Some(policy) = extra
            .get(PROFILE_OPTION_TLS_CERT_POLICY)
            .and_then(|v| RdpTlsCertPolicy::parse(v))
        {
            resolved.tls_cert_policy = policy;
        }
        if let Some(min) = extra
            .get(PROFILE_OPTION_TLS_MIN)
            .and_then(|v| RdpTlsMinVersion::parse(v))
        {
            resolved.min_tls_version = min;
        }
        if let Some(flag) = extra
            .get(PROFILE_OPTION_ALLOW_STANDARD_SECURITY)
            .and_then(|v| parse_bool(v))
        {
            resolved.allow_standard_security_fallback = flag;
        }
        if let Some(flag) = extra
            .get(PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES)
            .and_then(|v| parse_bool(v))
        {
            resolved.clipboard.allow_remote_files = flag;
        }
        if let Some(bytes) = extra
            .get(PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES)
            .and_then(|v| parse_positive_u64(v))
        {
            resolved.clipboard.max_total_transfer_bytes = bytes;
        }
        if let Some(batches) = extra
            .get(PROFILE_OPTION_CLIPBOARD_MAX_BATCHES)
            .and_then(|v| parse_positive_u32(v))
        {
            resolved.clipboard.max_batches = batches;
        }
        if let Some(secs) = extra
            .get(PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS)
            .and_then(|v| parse_positive_u64(v))
        {
            resolved.reactivation_timeout = Duration::from_secs(secs);
        }
        resolved
    }

    /// Convenience wrapper around [`Self::from_protocol_options`].
    pub fn from_profile(profile: &jsh_core::ConnectionProfile) -> Self {
        Self::from_protocol_options(&profile.options)
    }
}

impl Default for RdpConnectOptions {
    fn default() -> Self {
        Self::from_env_lookup(&|key| std::env::var(key).ok())
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_positive_u64(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().filter(|v| *v > 0)
}

fn parse_positive_u32(value: &str) -> Option<u32> {
    value.trim().parse::<u32>().ok().filter(|v| *v > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_lookup<'a>(
        pairs: &'a [(&'a str, &'a str)],
    ) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn legacy_env_defaults_are_preserved() {
        let opts = RdpConnectOptions::from_env_lookup(&env_lookup(&[
            (ENV_ALLOW_INSECURE_TLS, "1"),
            (ENV_TLS_MIN, "1.1"),
            (ENV_ALLOW_STANDARD_SECURITY, "true"),
            (ENV_ALLOW_REMOTE_CLIPBOARD_FILES, "yes"),
        ]));
        assert_eq!(opts.tls_cert_policy, RdpTlsCertPolicy::AcceptInvalid);
        assert_eq!(opts.min_tls_version, RdpTlsMinVersion::Tls11);
        assert!(opts.allow_standard_security_fallback);
        assert!(opts.clipboard.allow_remote_files);
        assert_eq!(opts.reactivation_timeout, Duration::from_secs(30));

        let secure = RdpConnectOptions::from_env_lookup(&env_lookup(&[]));
        assert_eq!(secure.tls_cert_policy, RdpTlsCertPolicy::SystemRoots);
        assert_eq!(secure.min_tls_version, RdpTlsMinVersion::Tls12);
        assert!(!secure.allow_standard_security_fallback);
        assert!(!secure.clipboard.allow_remote_files);
        assert_eq!(
            secure.clipboard.max_total_transfer_bytes,
            RdpClipboardOptions::DEFAULT_MAX_TOTAL_TRANSFER_BYTES
        );
        assert!(secure.clipboard.max_total_transfer_bytes >= 1024 * 1024 * 1024);
        assert_eq!(
            secure.clipboard.max_batches,
            RdpClipboardOptions::DEFAULT_MAX_BATCHES
        );
        assert!(secure.clipboard.max_batches >= 128);
        assert_eq!(
            secure.clipboard.quota_window,
            Some(RdpClipboardOptions::DEFAULT_QUOTA_WINDOW)
        );
    }

    #[test]
    fn min_tls_version_is_independent_of_cert_trust() {
        // Strict certificate validation must not clamp an explicit TLS 1.0/1.1
        // minimum (legacy servers with valid certs).
        let strict = RdpConnectOptions::from_env_lookup(&env_lookup(&[(ENV_TLS_MIN, "1.0")]));
        assert_eq!(strict.tls_cert_policy, RdpTlsCertPolicy::SystemRoots);
        assert_eq!(strict.min_tls_version, RdpTlsMinVersion::Tls10);
        let strict11 = RdpConnectOptions::from_env_lookup(&env_lookup(&[(ENV_TLS_MIN, "1.1")]));
        assert_eq!(strict11.min_tls_version, RdpTlsMinVersion::Tls11);
        // And self-signed acceptance does not force an old TLS minimum.
        let insecure =
            RdpConnectOptions::from_env_lookup(&env_lookup(&[(ENV_ALLOW_INSECURE_TLS, "1")]));
        assert_eq!(insecure.tls_cert_policy, RdpTlsCertPolicy::AcceptInvalid);
        assert_eq!(insecure.min_tls_version, RdpTlsMinVersion::Tls12);
    }

    #[test]
    fn tls_version_and_policy_parse_spellings() {
        assert_eq!(RdpTlsMinVersion::parse("1.0"), Some(RdpTlsMinVersion::Tls10));
        assert_eq!(RdpTlsMinVersion::parse("TLS1.3"), Some(RdpTlsMinVersion::Tls13));
        assert_eq!(RdpTlsMinVersion::parse("2.0"), None);
        assert_eq!(
            RdpTlsCertPolicy::parse("acceptInvalid"),
            Some(RdpTlsCertPolicy::AcceptInvalid)
        );
        assert_eq!(
            RdpTlsCertPolicy::parse("system_roots"),
            Some(RdpTlsCertPolicy::SystemRoots)
        );
        assert_eq!(RdpTlsCertPolicy::parse("bogus"), None);
    }

    #[test]
    fn quota_env_overrides_and_window_can_be_disabled() {
        let opts = RdpClipboardOptions::from_env_lookup(&env_lookup(&[
            (ENV_CLIPBOARD_MAX_TOTAL_BYTES, "12345"),
            (ENV_CLIPBOARD_MAX_BATCHES, "7"),
            (ENV_CLIPBOARD_QUOTA_WINDOW_SECS, "0"),
        ]));
        assert_eq!(opts.max_total_transfer_bytes, 12345);
        assert_eq!(opts.max_batches, 7);
        assert_eq!(opts.quota_window, None);
    }

    #[test]
    fn protocol_options_extra_overrides_defaults() {
        let mut extra = BTreeMap::new();
        extra.insert(PROFILE_OPTION_TLS_CERT_POLICY.into(), "acceptInvalid".into());
        extra.insert(PROFILE_OPTION_TLS_MIN.into(), "1.0".into());
        extra.insert(PROFILE_OPTION_ALLOW_STANDARD_SECURITY.into(), "1".into());
        extra.insert(PROFILE_OPTION_ALLOW_REMOTE_CLIPBOARD_FILES.into(), "true".into());
        extra.insert(PROFILE_OPTION_CLIPBOARD_MAX_TOTAL_BYTES.into(), "999".into());
        extra.insert(PROFILE_OPTION_CLIPBOARD_MAX_BATCHES.into(), "3".into());
        extra.insert(PROFILE_OPTION_REACTIVATION_TIMEOUT_SECS.into(), "12".into());
        let protocol = jsh_core::ProtocolOptions {
            extra,
            ..Default::default()
        };
        let opts = RdpConnectOptions::from_protocol_options(&protocol);
        assert_eq!(opts.tls_cert_policy, RdpTlsCertPolicy::AcceptInvalid);
        assert_eq!(opts.min_tls_version, RdpTlsMinVersion::Tls10);
        assert!(opts.allow_standard_security_fallback);
        assert!(opts.clipboard.allow_remote_files);
        assert_eq!(opts.clipboard.max_total_transfer_bytes, 999);
        assert_eq!(opts.clipboard.max_batches, 3);
        assert_eq!(opts.reactivation_timeout, Duration::from_secs(12));
    }

    #[test]
    fn cancel_token_is_shared_and_sticky() {
        let token = RdpCancelToken::new();
        assert!(!token.is_cancelled());
        let clone = token.clone();
        clone.cancel();
        assert!(token.is_cancelled());
        assert!(clone.is_cancelled());
    }
}
