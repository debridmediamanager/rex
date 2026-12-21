//! rex-direct: a plex.direct of rex's own, from a provider (docs/rex-direct-api.md). rex POSTs
//! its machineIdentifier with the claim's server token to the provider (`REGISTER_URL`, DMM's,
//! or `REX_DIRECT_URL`), which checks with plex.tv that the token's account owns that server,
//! points a name of its choosing at the IP the request came from and answers that name with a
//! certificate for it (dmm `src/pages/api/rex-direct/register.ts`). rex serves that certificate
//! to a client asking for that name and announces `https://<name>:<port>` beside
//! `--announce-url`'s list, so the Plex apps reach it over HTTPS from anywhere without the
//! operator owning a domain. On by default; `REX_DIRECT_URL=off` turns it off. It may also
//! answer a name on rex's LAN (`lanHostname`, at the `lanIp` rex sent), served and announced
//! after it: plex.tv turns rex's plain LAN connection into a plex.direct name rex has no
//! certificate for, so a client at home otherwise reaches rex only through the router.
//!
//! The provider knows rex by its claim, so rex registers only once claimed: before the port
//! opens on a claimed start, or the moment a claim lands (`plextv::finish_claim`). Registering
//! again every 6 h is the dynamic DNS (DMM writes the record only when the IP changed) and
//! picks up a renewed certificate without a restart. The answer is kept in `rex-direct.json`
//! beside the catalog, owner-only since it holds the private key, and serves a start the
//! provider does not answer. Nothing here is ever fatal: without an answer rex runs as it would
//! without rex-direct.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde_json::{json, Value};

use super::logging::{info, warning};
use super::plextv::{Beat, PlexTv};
use super::upstream;

const REGISTER_URL: &str = "https://debridmediamanager.com/api/rex-direct/register";
const REFRESH: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(600);
/// A 403 is DMM's "The Plex account does not own this server", which it also answers right after
/// a claim, before plex.tv's /api/v2/resources lists the server (kids, 2026-11-04: the claim's
/// 403, then a 202 ten minutes on, at the old retry). So the first 403s since `start` ask again
/// in a minute: ten of them, covering the 10 minutes that retry found the listing inside.
const SOON: Duration = Duration::from_secs(60);
const SOON_REFUSALS: u32 = 10;
/// Short: the start waits on it before the port opens.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What the TLS port serves, by SNI: the rex-direct certificate for its name, its LAN name and
/// any other under its wildcard, `--tls-cert`'s for every other name (no SNI included), and the
/// rex-direct one for every name when there is no `--tls-cert`.
#[derive(Debug)]
pub(crate) struct Certificates {
    pub base: Option<Arc<CertifiedKey>>,
    /// The rex-direct name, whether a LAN name sits under it, and its certificate, replaced in
    /// place by a renewal.
    direct: Mutex<Option<(String, bool, Arc<CertifiedKey>)>>,
}

impl Certificates {
    pub(crate) fn new(base: Option<Arc<CertifiedKey>>) -> Self {
        Self { base, direct: Mutex::new(None) }
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let direct = self
            .direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        pick(self.base.as_ref(), direct.as_ref(), hello.server_name())
    }
}

fn pick<T: Clone>(base: Option<&T>, direct: Option<&(String, bool, T)>, sni: Option<&str>) -> Option<T> {
    match direct {
        Some((name, lan, key)) if base.is_none() || covers(name, *lan, sni) => Some(key.clone()),
        _ => base.cloned(),
    }
}

/// `sni` is `name`, another name under the shared wildcard (`*.<name's parent>`), or, when
/// the provider gave a LAN name, one label under `name` itself, where that name lives (a
/// per-server `*.<name>`). The parent is read off the name the provider answered, so a test
/// stub's domain works as DMM's does. A per-host certificate is for `name` itself.
fn covers(name: &str, lan: bool, sni: Option<&str>) -> bool {
    let Some(sni) = sni.map(str::to_ascii_lowercase) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let parent = name.split_once('.').map_or("", |(_, parent)| parent);
    let under = |domain: &str| {
        domain.contains('.')
            && sni
                .strip_suffix(domain)
                .and_then(|label| label.strip_suffix('.'))
                .is_some_and(|label| !label.is_empty() && !label.contains('.'))
    };
    sni == name || under(parent) || (lan && under(&name))
}

/// The provider's answer: the name, the IP it points at, and the certificate for that name.
pub(crate) struct Registration {
    hostname: String,
    ip: String,
    /// A name on rex's LAN under `hostname`, and the address the provider says it points at.
    lan_hostname: Option<String>,
    lan_ip: Option<String>,
    /// The IPv6 the provider pointed an AAAA at, once it found rex there.
    ipv6: Option<String>,
    certificate: String,
    private_key: String,
    /// The answer as the provider sent it: what `rex-direct.json` holds.
    raw: Vec<u8>,
}

/// An answer, from the provider or from `rex-direct.json`. Errors never quote it: it holds the key.
fn parse(body: &[u8]) -> Result<Registration, String> {
    let answer: Value = serde_json::from_slice(body).map_err(|error| format!("not JSON ({error})"))?;
    let field = |name: &str| {
        answer
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("no {name} in the answer"))
    };
    // Each name becomes an announced URL and an SNI rule: a DNS name and nothing else.
    let dns_name = |name: &str| name.contains('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let hostname = field("hostname")?;
    if !dns_name(&hostname) {
        return Err("the answer's hostname is not a DNS name".to_string());
    }
    // Optional: null is its absence, anything else must be a name.
    let lan_hostname = match answer.get("lanHostname") {
        None | Some(Value::Null) => None,
        Some(name) => Some(name.as_str().filter(|name| dns_name(name)).ok_or("the answer's lanHostname is not a DNS name")?.to_string()),
    };
    Ok(Registration {
        hostname,
        ip: field("ip")?,
        lan_hostname,
        lan_ip: answer.get("lanIp").and_then(Value::as_str).filter(|ip| !ip.is_empty()).map(str::to_string),
        ipv6: answer.get("ipv6").and_then(Value::as_str).filter(|ip| !ip.is_empty()).map(str::to_string),
        certificate: field("certificate")?,
        private_key: field("privateKey")?,
        raw: body.to_vec(),
    })
}

/// No answer to serve: a provider still issuing the certificate (202, not a failure), or a
/// failure. Either way rex keeps serving what it has.
#[derive(Debug, PartialEq)]
enum Later {
    Pending(Duration, Option<String>),
    Failed(String),
    /// A 403: the provider's plex.tv check found no server of the account's with this id.
    Refused(String),
}

impl Later {
    /// A 202's body: `retryAfter` seconds, kept within 15 s .. 10 min (60 s when it is not a
    /// whole number), and why, if it says.
    fn pending(body: &[u8]) -> Self {
        let answer = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
        let after = answer.get("retryAfter").and_then(Value::as_u64).map_or(60, |seconds| seconds.clamp(15, 600));
        Self::Pending(Duration::from_secs(after), reason(&answer))
    }

    /// `refused` counts the 403s since `start`.
    fn after(&self, refused: &mut u32) -> Duration {
        match self {
            Self::Pending(after, _) => *after,
            Self::Failed(_) => RETRY,
            Self::Refused(_) => {
                *refused += 1;
                if *refused <= SOON_REFUSALS { SOON } else { RETRY }
            }
        }
    }

    fn log(&self, after: Duration) {
        match self {
            Self::Pending(after, why) => info!(
                "rex-direct: the provider is still issuing the certificate{}; asking again in {} s",
                why.as_ref().map(|why| format!(" ({why})")).unwrap_or_default(),
                after.as_secs()
            ),
            Self::Failed(why) | Self::Refused(why) => {
                warning!("rex-direct: registration failed: {why}; retrying in {} min", after.as_secs() / 60)
            }
        }
    }
}

/// The provider says why in `error`.
fn reason(answer: &Value) -> Option<String> {
    answer.get("error").and_then(Value::as_str).map(str::to_string)
}

/// The answer carries a private key and the request the claim's token: https only, or plain
/// http to this machine (a test's stub).
fn trusted(url: &str) -> bool {
    upstream::scheme_host(url).is_some_and(|(tls, host)| {
        tls || host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
    })
}

/// `--announce-url`'s list with the rex-direct URL appended.
fn announce_list(announce: Option<&str>, direct: Option<&str>) -> Option<String> {
    let list = announce.into_iter().chain(direct).filter(|url| !url.is_empty()).collect::<Vec<_>>();
    (!list.is_empty()).then(|| list.join(","))
}

/// The LAN address `--announce-url` names, when it does: the first RFC 1918 IPv4 among its plain
/// `http://` entries. That is how a setup tells rex its LAN address when rex cannot read it
/// itself (Docker without host networking announces its bridge address, a VPN its tunnel's;
/// docs/setup.md), so the provider's LAN name follows it rather than the interface.
fn announced_lan_ipv4(announce: Option<&str>) -> Option<std::net::Ipv4Addr> {
    announce?
        .split(',')
        .filter_map(|url| url.trim().strip_prefix("http://"))
        .filter_map(|rest| rest.split(['/', ':']).next()?.parse::<std::net::Ipv4Addr>().ok())
        .find(std::net::Ipv4Addr::is_private)
}

/// `REX_PUBLISH_PUBLIC_ADDRESS` (`1`, `true`, `yes` or `on`): name rex-direct's address and port in
/// plex.tv's SERVER record (`public_mapping`). Off by default: plex.tv then lists a plain
/// `http://<public ip>:<port>` connection beside rex-direct's https one, which a client allowed
/// insecure connections may use, its token in cleartext (rex#40, findings "A server record with no
/// public address is 'not reachable'"). Integrations that read the record (Trakt's Plex Sync) need it.
pub(super) fn publish_public_address() -> bool {
    std::env::var("REX_PUBLISH_PUBLIC_ADDRESS")
        .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// What plex.tv's SERVER record names as rex's public address and port: the IPv4 the provider
/// points rex-direct's name at and the port the name is announced on, as a PMS with Remote
/// Access names the IPv4 `v4.plex.tv` saw and its manually specified port
/// (`tests/fixtures/plextv_remote_access_s1436.json`). The provider's `ip` is the address its
/// request came from, the same one. None for anything plex.tv could not reach rex at: IPv6 (a
/// PMS reads only IPv4 there) or what `public_v4` refuses (private, shared 100.64/10, loopback,
/// link-local, benchmarking, reserved). The documentation ranges pass: no provider answers one,
/// and the suites' stub provider does.
pub(super) fn public_mapping(ip: &str, port: u16) -> Option<(String, u16)> {
    let parsed: std::net::Ipv4Addr = ip.parse().ok()?;
    (port != 0 && (super::public_v4(ip).is_some() || parsed.is_documentation())).then(|| (parsed.to_string(), port))
}

/// The global IPv6 (2000::/3) this machine reaches the internet from: the source address of a
/// route to a public IPv6. Connecting a UDP socket sends nothing.
pub(super) fn public_ipv6() -> Option<std::net::Ipv6Addr> {
    let socket = std::net::UdpSocket::bind("[::]:0").ok()?;
    prefer_stable_source(&socket);
    socket.connect("[2001:4860:4860::8888]:53").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V6(ip) if global_ipv6(ip) => Some(ip),
        _ => None,
    }
}

/// Asks for the machine's stable IPv6 rather than a privacy (temporary) one, which the OS uses for
/// outgoing connections where privacy extensions are on, replaces about daily, and which a
/// router's firewall rule for this machine does not match (RFC 5014 on Linux).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn prefer_stable_source(socket: &std::net::UdpSocket) {
    set_ipv6_option(socket, libc::IPV6_ADDR_PREFERENCES, libc::IPV6_PREFER_SRC_PUBLIC);
}

/// macOS's own switch: `IPV6_PREFER_TEMPADDR` (netinet6/in6.h, not in the libc crate) set to 0.
#[cfg(target_os = "macos")]
fn prefer_stable_source(socket: &std::net::UdpSocket) {
    set_ipv6_option(socket, 63, 0);
}

// ponytail: Windows has no socket option for it, so rex offers its temporary address there; the
// 6-hourly registration follows it. Read the stable one with GetAdaptersAddresses if that leaves
// Windows users without an AAAA.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn prefer_stable_source(_socket: &std::net::UdpSocket) {}

/// Best effort: a kernel without the option keeps its default source address.
#[cfg(unix)]
fn set_ipv6_option(socket: &std::net::UdpSocket, option: libc::c_int, value: libc::c_int) {
    use std::os::fd::AsRawFd;
    // SAFETY: an int option on a socket this function borrows.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            option,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// Global unicast, and not documentation, Teredo or 6to4: DMM's `isGlobalIpv6`.
fn global_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    first & 0xe000 == 0x2000 && first != 0x2002 && !(first == 0x2001 && (second == 0 || second == 0x0db8))
}

/// The server's rex-direct registration: what it registers as and announces with.
pub(crate) struct RexDirect {
    /// `REX_DIRECT_KEY`, for a provider that wants one; DMM's ignores it.
    key: Option<String>,
    url: String,
    machine: String,
    name: String,
    announce: Option<String>,
    pub(super) port: u16,
    /// `--port`, which the LAN name is announced on: a client at home reaches rex directly,
    /// not through the router's forward that `REX_DIRECT_PORT` names.
    lan_port: u16,
    file: PathBuf,
    certificates: Arc<Certificates>,
}

/// `PlexTv` is `Debug`; this never prints the key.
impl std::fmt::Debug for RexDirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RexDirect").field("url", &self.url).finish_non_exhaustive()
    }
}

impl RexDirect {
    /// On unless `REX_DIRECT_URL` is `off` or not https. `machine` is the identity rex
    /// announces on; a placeholder one is every copy's and can never be claimed.
    pub(crate) fn configured(
        machine: &str,
        name: &str,
        announce: Option<String>,
        port: u16,
        catalog: &std::path::Path,
        certificates: Arc<Certificates>,
    ) -> Option<Self> {
        let url = std::env::var("REX_DIRECT_URL").ok().filter(|url| !url.is_empty()).unwrap_or_else(|| REGISTER_URL.to_string());
        if url.eq_ignore_ascii_case("off") || super::placeholder_machine(machine) {
            return None;
        }
        if !trusted(&url) {
            warning!("rex-direct: off -- REX_DIRECT_URL must be https:// (plain http only to this machine): the answer carries a private key and the request the claim's token");
            return None;
        }
        Some(Self {
            key: std::env::var("REX_DIRECT_KEY").ok().filter(|key| !key.is_empty()),
            url,
            machine: machine.to_string(),
            name: name.to_string(),
            announce,
            // The port routers forward to rex, when it is not rex's own.
            port: std::env::var("REX_DIRECT_PORT").ok().and_then(|port| port.parse().ok()).unwrap_or(port),
            lan_port: port,
            file: super::plextv::claim_path(catalog).with_file_name("rex-direct.json"),
            certificates,
        })
    }

    /// Unclaimed, it waits for the claim; said once, here.
    pub(crate) fn wait(self, plextv: &PlexTv) {
        info!("rex-direct: registers with {} once claimed (POST /myplex/claim)", self.url);
        *plextv.direct.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(self);
    }

    /// `offer_ipv6`: send `publicIpv6`. Never before the port opens, where the provider's check
    /// finds nothing listening and drops the AAAA.
    fn register(&self, claim: &super::plextv::SharedClaim, token: &str, offer_ipv6: bool) -> Result<Registration, Later> {
        let mut body = json!({"machineIdentifier": self.machine});
        // For a LAN name: plex.tv turns rex's http LAN connection into a plex.direct name rex
        // has no certificate for. Only RFC 1918, since the provider's record takes it on trust.
        if let Some(ip) = announced_lan_ipv4(self.announce.as_deref()).or_else(super::plextv::lan_ipv4) {
            body["lanIp"] = json!(ip.to_string());
        }
        // For an AAAA, which reaches rex on a connection with no public IPv4 (CGNAT): the provider
        // connects back to it on `port` and points the AAAA there only when rex answers. Empty
        // without one, so the provider drops an AAAA that no longer reaches rex.
        if offer_ipv6 {
            body["publicIpv6"] = json!(public_ipv6().map(|ip| ip.to_string()).unwrap_or_default());
            body["port"] = json!(self.port);
        }
        let body = body.to_string();
        let mut headers = vec![
            ("Content-Type", "application/json".to_string()),
            ("User-Agent", upstream::UPSTREAM_UA.to_string()),
            // How the provider knows the caller owns this server: it asks plex.tv with them.
            ("X-Plex-Token", token.to_string()),
            ("X-Plex-Client-Identifier", self.machine.clone()),
        ];
        if let Some(key) = &self.key {
            headers.push(("Authorization", format!("Bearer {key}")));
        }
        let (status, _, answer) = upstream::fetch("POST", &self.url, &headers, body.as_bytes(), TIMEOUT).map_err(Later::Failed)?;
        match status {
            200 => parse(&answer).map_err(Later::Failed),
            202 => Err(Later::pending(&answer)),
            _ => {
                let reason = serde_json::from_slice::<Value>(&answer).ok().as_ref().and_then(reason);
                let why = format!("HTTP {status}{}", reason.map(|reason| format!(" ({reason})")).unwrap_or_default());
                // The provider checks the token with plex.tv: its 401 or 403 may be plex.tv's refusal.
                if matches!(status, 401 | 403) {
                    super::plextv::suspect(claim, &format!("rex-direct's provider answered {why}"), Duration::ZERO);
                }
                Err(if status == 403 { Later::Refused(why) } else { Later::Failed(why) })
            }
        }
    }

    /// Serve, keep and announce an answer that differs from `previous`.
    fn apply(&self, fresh: &Registration, previous: Option<&Registration>, plextv: &PlexTv) -> Result<(), String> {
        if previous.is_some_and(|previous| previous.raw == fresh.raw) {
            return Ok(());
        }
        let key = super::certified_key(fresh.certificate.as_bytes(), fresh.private_key.as_bytes(), "from the rex-direct provider")?;
        *self.certificates.direct.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((fresh.hostname.clone(), fresh.lan_hostname.is_some(), key));
        if let Err(error) = self.keep(&fresh.raw) {
            warning!("rex-direct: could not keep {}: {error}", self.file.display());
        }
        if previous.is_none_or(|previous| (&previous.hostname, &previous.lan_hostname) != (&fresh.hostname, &fresh.lan_hostname)) {
            let mut urls = vec![format!("https://{}:{}", fresh.hostname, self.port)];
            urls.extend(fresh.lan_hostname.iter().map(|lan| format!("https://{lan}:{}", self.lan_port)));
            *plextv.beat.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                announce_list(self.announce.as_deref(), Some(&urls.join(","))).map(|url| Beat {
                    machine: self.machine.clone(),
                    url,
                    name: self.name.clone(),
                });
        }
        super::plextv::set_public(plextv, public_mapping(&fresh.ip, self.port).filter(|_| publish_public_address()));
        if previous.is_none_or(|previous| (&previous.hostname, &previous.ip, &previous.ipv6) != (&fresh.hostname, &fresh.ip, &fresh.ipv6)) {
            let ipv6 = fresh.ipv6.as_ref().map(|ip| format!(" and {ip}")).unwrap_or_default();
            info!("rex-direct: https://{}:{} -> {}{ipv6}", fresh.hostname, self.port, fresh.ip);
        }
        if let Some(lan) = fresh.lan_hostname.as_ref().filter(|_| {
            previous.is_none_or(|previous| (&previous.lan_hostname, &previous.lan_ip) != (&fresh.lan_hostname, &fresh.lan_ip))
        }) {
            let ip = fresh.lan_ip.as_ref().map(|ip| format!(" -> {ip}")).unwrap_or_default();
            info!("rex-direct: https://{lan}:{}{ip} (LAN)", self.lan_port);
        }
        Ok(())
    }

    /// Register with the claim's server token and serve what comes back.
    fn attempt(&self, previous: Option<&Registration>, plextv: &Arc<PlexTv>, offer_ipv6: bool) -> Result<Registration, Later> {
        let token = super::plextv::claim_token(&plextv.claim).ok_or_else(|| Later::Failed("not claimed".to_string()))?;
        let registered = self.register(&plextv.claim, &token, offer_ipv6);
        // Whatever it answered, the provider may have asked plex.tv with the token (`settle_after_provider`).
        super::plextv::settle_after_provider(Arc::clone(plextv));
        let fresh = registered?;
        self.apply(&fresh, previous, plextv).map_err(Later::Failed)?;
        Ok(fresh)
    }

    /// `rex-direct.json`, owner-only from its first byte: it holds the private key.
    fn keep(&self, raw: &[u8]) -> std::io::Result<()> {
        if std::fs::read(&self.file).is_ok_and(|kept| kept == raw) {
            return Ok(());
        }
        crate::platform::write_atomic(&self.file, raw, true)
    }

    /// Once claimed, on the caller's thread (a claimed start's, before the port opens): the
    /// provider's answer, else the one kept, else none. Then a thread registers again every
    /// 6 h, 10 min after a failure (1 min after one of the first 403s), and when a 202 says. The
    /// first call names no IPv6 (the port may not be open yet); with one to offer, the thread's
    /// first call comes a minute on, when the provider's check can find rex there.
    pub(crate) fn start(self, plextv: Arc<PlexTv>) {
        let mut refused = 0;
        let (mut current, mut next) = match self.attempt(None, &plextv, false) {
            Ok(fresh) => (Some(fresh), REFRESH),
            Err(later) => {
                let after = later.after(&mut refused);
                later.log(after);
                let kept = std::fs::read(&self.file)
                    .map_err(|error| error.to_string())
                    .and_then(|kept| parse(&kept))
                    .and_then(|kept| self.apply(&kept, None, &plextv).map(|_| kept))
                    .ok();
                match (&kept, &later) {
                    (Some(_), _) => info!("rex-direct: serving the answer kept in {} until the provider answers", self.file.display()),
                    (None, Later::Failed(_) | Later::Refused(_)) => warning!("rex-direct: running without it until the provider answers"),
                    (None, Later::Pending(..)) => {}
                }
                (kept, after)
            }
        };
        if public_ipv6().is_some() {
            next = next.min(SOON);
        }
        let _ = thread::Builder::new().name("rex-direct".to_string()).spawn(move || loop {
            thread::sleep(next);
            next = match self.attempt(current.as_ref(), &plextv, true) {
                Ok(fresh) => {
                    current = Some(fresh);
                    REFRESH
                }
                Err(later) => {
                    let after = later.after(&mut refused);
                    later.log(after);
                    after
                }
            };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Meaningful only on a Linux machine with a global IPv6 and privacy addresses on
    /// (`use_tempaddr=2`), where the kernel's own pick for an outgoing connection is temporary.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_ipv6_offered_is_the_stable_one_not_a_privacy_address() {
        let Some(ip) = public_ipv6() else { return eprintln!("no global IPv6 here") };
        let hex: String = ip.octets().iter().map(|byte| format!("{byte:02x}")).collect();
        let table = std::fs::read_to_string("/proc/net/if_inet6").unwrap();
        let line = table.lines().find(|line| line.starts_with(&hex)).expect("one of this machine's addresses");
        let flags = u32::from_str_radix(line.split_whitespace().nth(4).unwrap(), 16).unwrap();
        assert_eq!(flags & 0x01, 0, "{ip} is a temporary (privacy) address");
    }

    #[test]
    fn only_a_public_ipv4_is_the_records_public_address() {
        assert_eq!(public_mapping("84.132.10.20", 32500), Some(("84.132.10.20".to_string(), 32500)));
        for ip in ["192.168.1.20", "10.0.0.5", "172.20.0.1", "100.101.1.2", "127.0.0.1", "169.254.1.1", "0.0.0.0",
                   "198.18.0.9", "192.0.0.8", "224.0.0.1", "255.255.255.255",
                   "2a01:4f8:c015:baa3::1", "", "rex.example"] {
            assert_eq!(public_mapping(ip, 32400), None, "{ip}");
        }
        assert_eq!(public_mapping("84.132.10.20", 0), None);
    }

    #[test]
    fn only_a_global_ipv6_is_offered_for_an_aaaa() {
        for (ip, want) in [
            ("2a01:4f8:c012:e7cd::1", true),
            ("2003:e5:1f00::1", true),
            ("3fff::1", true),
            ("::1", false),
            ("fd00::1", false),
            ("fe80::1", false),
            ("ff02::1", false),
            ("2001:db8::1", false),
            ("2001:0:4136:e378::1", false),
            ("2002:c000:204::1", false),
            ("::ffff:203.0.113.7", false),
        ] {
            assert_eq!(global_ipv6(ip.parse().unwrap()), want, "{ip}");
        }
    }

    #[test]
    fn the_answer_carries_the_ipv6_the_provider_found_rex_at() {
        let answer = |extra: Value| {
            let mut answer = json!({"hostname": "a1b2.rex-direct.test", "ip": "203.0.113.7", "certificate": "C", "privateKey": "K"});
            answer.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            parse(answer.to_string().as_bytes()).unwrap()
        };
        assert_eq!(answer(json!({"ipv6": "2a01:4f8::1"})).ipv6.as_deref(), Some("2a01:4f8::1"));
        assert_eq!(answer(json!({})).ipv6, None);
        assert_eq!(answer(json!({"ipv6": ""})).ipv6, None);
    }

    #[test]
    fn its_name_and_its_wildcard_get_the_rex_direct_certificate() {
        let direct = ("a1b2.rex-direct.debridmediamanager.com".to_string(), false, "direct");
        let cases = [
            (Some("a1b2.rex-direct.debridmediamanager.com"), "direct"),
            (Some("A1B2.Rex-Direct.DebridMediaManager.com"), "direct"),
            // Another server's name under the same wildcard: the certificate covers it.
            (Some("ffff.rex-direct.debridmediamanager.com"), "direct"),
            (Some("rex.example.com"), "base"),
            (None, "base"),
            // Not under the wildcard: a deeper name, a lookalike, the parent itself.
            (Some("x.a1b2.rex-direct.debridmediamanager.com"), "base"),
            (Some("evilrex-direct.debridmediamanager.com"), "base"),
            (Some("rex-direct.debridmediamanager.com"), "base"),
        ];
        for (sni, want) in cases {
            assert_eq!(pick(Some(&"base"), Some(&direct), sni), Some(want), "SNI {sni:?}");
        }
    }

    #[test]
    fn without_a_base_certificate_every_name_gets_rex_direct_and_without_either_none() {
        let direct = ("a1b2.rex-direct.test".to_string(), false, "direct");
        for sni in [Some("a1b2.rex-direct.test"), Some("rex.example.com"), None] {
            assert_eq!(pick(None, Some(&direct), sni), Some("direct"), "SNI {sni:?}");
            assert_eq!(pick(Some(&"base"), None, sni), Some("base"), "SNI {sni:?}");
            assert_eq!(pick::<&str>(None, None, sni), None, "SNI {sni:?}");
        }
    }

    #[test]
    fn the_answer_is_read_and_a_broken_one_refused_without_quoting_it() {
        let answer = json!({
            "hostname": "a1b2.rex-direct.debridmediamanager.com", "hash": "a1b2", "ip": "203.0.113.7",
            "certificate": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "privateKey": "-----BEGIN EC PRIVATE KEY-----\nSECRET\n-----END EC PRIVATE KEY-----\n",
        })
        .to_string();
        let parsed = parse(answer.as_bytes()).expect("the answer parses");
        assert_eq!(parsed.hostname, "a1b2.rex-direct.debridmediamanager.com");
        assert_eq!(parsed.ip, "203.0.113.7");
        assert!(parsed.certificate.contains("BEGIN CERTIFICATE"));
        assert!(parsed.private_key.contains("SECRET"));
        assert_eq!(parsed.raw, answer.as_bytes());

        let mut missing: Value = serde_json::from_str(&answer).unwrap();
        missing.as_object_mut().unwrap().remove("privateKey");
        assert_eq!(parse(missing.to_string().as_bytes()).err().as_deref(), Some("no privateKey in the answer"));
        let mut bad = missing.clone();
        bad["privateKey"] = json!("SECRET");
        bad["hostname"] = json!("evil.example/path");
        let error = parse(bad.to_string().as_bytes()).err().expect("a non-DNS hostname is refused");
        assert!(!error.contains("SECRET") && !error.contains("evil"), "{error}");
        let error = parse(b"{\"privateKey\": \"SECRET\"").err().expect("truncated JSON is refused");
        assert!(!error.contains("SECRET"), "{error}");
    }

    #[test]
    fn with_a_lan_name_one_label_under_the_name_gets_the_rex_direct_certificate_too() {
        let name = "a1b2.rex-direct.debridmediamanager.com";
        // (SNI, with a LAN name, without one)
        let cases = [
            (Some("lan.a1b2.rex-direct.debridmediamanager.com"), "direct", "base"),
            (Some("LAN.A1B2.Rex-Direct.DebridMediaManager.com"), "direct", "base"),
            (Some("a1b2.rex-direct.debridmediamanager.com"), "direct", "direct"),
            // The shared wildcard's rule stays.
            (Some("ffff.rex-direct.debridmediamanager.com"), "direct", "direct"),
            // A deeper name, lookalikes, an empty label, the parent itself.
            (Some("x.lan.a1b2.rex-direct.debridmediamanager.com"), "base", "base"),
            (Some("lan.xa1b2.rex-direct.debridmediamanager.com"), "base", "base"),
            (Some("lan.a1b2.rex-direct.debridmediamanager.com.evil.example"), "base", "base"),
            (Some(".a1b2.rex-direct.debridmediamanager.com"), "base", "base"),
            (Some("rex-direct.debridmediamanager.com"), "base", "base"),
            (None, "base", "base"),
        ];
        for (sni, with_lan, without) in cases {
            assert_eq!(pick(Some(&"base"), Some(&(name.to_string(), true, "direct")), sni), Some(with_lan), "SNI {sni:?}, LAN name");
            assert_eq!(pick(Some(&"base"), Some(&(name.to_string(), false, "direct")), sni), Some(without), "SNI {sni:?}, none");
        }
    }

    #[test]
    fn the_lan_address_announce_url_names_is_the_one_sent_as_lan_ip() {
        let ip = |list: &str| announced_lan_ipv4(Some(list)).map(|ip| ip.to_string());
        assert_eq!(ip("http://192.168.1.20:32400").as_deref(), Some("192.168.1.20"));
        assert_eq!(ip("https://rex.example.com:32400, http://10.0.0.5:32400/").as_deref(), Some("10.0.0.5"));
        // A public or tunnel address, an https entry and a host name name no LAN address.
        assert_eq!(ip("http://203.0.113.7:32400,http://100.101.1.2:32400"), None);
        assert_eq!(ip("https://192.168.1.20:32400"), None);
        assert_eq!(ip("http://rex.local:32400"), None);
        assert_eq!(ip(""), None);
        assert_eq!(announced_lan_ipv4(None), None);
    }

    #[test]
    fn a_lan_name_is_optional_and_a_broken_one_refuses_the_whole_answer() {
        let mut answer = json!({
            "hostname": "a1b2.rex-direct.debridmediamanager.com", "ip": "203.0.113.7",
            "certificate": "CERT", "privateKey": "SECRET",
            "lanHostname": "lan.a1b2.rex-direct.debridmediamanager.com", "lanIp": "192.168.1.20",
        });
        let parsed = parse(answer.to_string().as_bytes()).expect("the answer parses");
        assert_eq!(parsed.lan_hostname.as_deref(), Some("lan.a1b2.rex-direct.debridmediamanager.com"));
        assert_eq!(parsed.lan_ip.as_deref(), Some("192.168.1.20"));
        answer["lanHostname"] = Value::Null;
        assert_eq!(parse(answer.to_string().as_bytes()).map(|parsed| parsed.lan_hostname).ok(), Some(None));
        answer.as_object_mut().unwrap().remove("lanHostname");
        answer.as_object_mut().unwrap().remove("lanIp");
        let parsed = parse(answer.to_string().as_bytes()).expect("an answer without a LAN name parses");
        assert_eq!((parsed.lan_hostname, parsed.lan_ip), (None, None));
        for bad in [json!("lan.evil.example/x"), json!("evil"), json!(""), json!(7)] {
            answer["lanHostname"] = bad.clone();
            let error = parse(answer.to_string().as_bytes()).err().unwrap_or_else(|| panic!("{bad} is refused"));
            assert_eq!(error, "the answer's lanHostname is not a DNS name");
        }
    }

    #[test]
    fn a_202_waits_its_retry_after_within_15_s_and_10_min() {
        let wait = |body: &str| Later::pending(body.as_bytes());
        assert_eq!(wait(r#"{"retryAfter": 30, "error": "issuing"}"#), Later::Pending(Duration::from_secs(30), Some("issuing".to_string())));
        assert_eq!(wait(r#"{"retryAfter": 1}"#), Later::Pending(Duration::from_secs(15), None));
        assert_eq!(wait(r#"{"retryAfter": 86400}"#), Later::Pending(Duration::from_secs(600), None));
        for body in ["{}", r#"{"retryAfter": -5}"#, r#"{"retryAfter": "30"}"#, r#"{"retryAfter": 2.5}"#, "not json", ""] {
            assert_eq!(wait(body).after(&mut 0), Duration::from_secs(60), "{body:?}");
        }
        assert_eq!(Later::Failed("HTTP 500".to_string()).after(&mut 0), RETRY);
    }

    /// DMM's answer to a registration plex.tv does not yet list as the account's server
    /// (`src/utils/plexServerOwner.ts`), as rex logged it on kids right after a claim, 2026-11-04.
    const NOT_OWNED: &str = r#"{"error":"The Plex account does not own this server"}"#;

    /// A provider on loopback answering each registration with the next of `answers`.
    fn provider(answers: Vec<(u16, &'static str)>) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/rex-direct/register", listener.local_addr().unwrap());
        thread::spawn(move || {
            for (status, body) in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let answer = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                reader.get_mut().write_all(answer.as_bytes()).unwrap();
            }
        });
        url
    }

    #[test]
    fn a_403_right_after_a_claim_asks_again_in_a_minute_and_repeated_ones_every_10_min() {
        let direct = RexDirect {
            key: None,
            url: provider(vec![(403, NOT_OWNED), (403, NOT_OWNED)]),
            machine: "a1b2c3".to_string(),
            name: "rex".to_string(),
            announce: None,
            port: 32400,
            lan_port: 32400,
            file: PathBuf::from("rex-direct.json"),
            certificates: Arc::new(Certificates::new(None)),
        };
        // Unclaimed, so the refusal's `suspect` asks plex.tv nothing here.
        let claim = Arc::new(std::sync::Mutex::new(super::super::plextv::Claim::load(
            "a1b2c3",
            std::env::temp_dir().join(format!("rex-direct-unclaimed-{}", super::super::plextv::uuid4())),
            "rex",
            "1.0",
        )));
        let refusal = direct.register(&claim, "SERVER-TOKEN", true).err().expect("a 403 is no answer");
        assert_eq!(refusal, Later::Refused("HTTP 403 (The Plex account does not own this server)".to_string()));
        // plex.tv lists a just-claimed server late: the next tries come at the short interval...
        let mut refused = 0;
        let waits = (0..SOON_REFUSALS + 2).map(|_| refusal.after(&mut refused)).collect::<Vec<_>>();
        assert_eq!(waits[..SOON_REFUSALS as usize], vec![Duration::from_secs(60); SOON_REFUSALS as usize][..]);
        // ...and a refusal that lasts falls back to the 10-minute retry, not hammering the provider.
        assert_eq!(waits[SOON_REFUSALS as usize..], [RETRY, RETRY]);
        // Other failures and a 202 do not spend or need the short tries.
        assert_eq!(Later::Failed("HTTP 401 (Invalid API key)".to_string()).after(&mut 0), RETRY);
        let mut none = 0;
        assert_eq!(Later::pending(br#"{"retryAfter": 60}"#).after(&mut none), Duration::from_secs(60));
        assert_eq!(none, 0);
        // The second refusal comes through register too: the stub answered both.
        assert!(matches!(direct.register(&claim, "SERVER-TOKEN", true), Err(Later::Refused(_))));
    }

    /// plex.tv listed kids' just-claimed server somewhere inside the old 10-minute retry that found
    /// it (2026-11-04), not at a known minute: the short tries must cover those 10 minutes, or a
    /// listing at minute 6 to 10 waits for the first long retry, later than the old schedule.
    #[test]
    fn the_short_tries_cover_the_old_retry_before_falling_back() {
        let refusal = Later::Refused("HTTP 403".to_string());
        let mut refused = 0;
        let mut attempts = vec![Duration::ZERO];
        while attempts.len() < 40 {
            let wait = refusal.after(&mut refused);
            attempts.push(*attempts.last().unwrap() + wait);
        }
        // Whenever the listing lands, the next try is no later than the old schedule's, every 10 min from the claim.
        for listed in (0..=3600).step_by(30) {
            let next = attempts.iter().find(|at| at.as_secs() >= listed).unwrap().as_secs();
            let old = listed.div_ceil(RETRY.as_secs()) * RETRY.as_secs();
            assert!(next <= old, "listed at {listed} s: tried at {next} s, the old schedule at {old} s");
        }
    }

    #[test]
    fn the_provider_is_https_or_on_this_machine() {
        for url in ["https://debridmediamanager.com/api/rex-direct/register", "HTTPS://provider.example/x",
                    "http://127.0.0.1:8080/r", "http://127.9.9.9/r", "http://localhost:9/r", "http://[::1]:9/r",
                    "http://[::ffff:127.0.0.1]:9/r"] {
            assert!(trusted(url), "{url}");
        }
        for url in ["http://provider.example/r", "http://10.0.0.1/r", "http://localhost.example/r",
                    "http://127.0.0.1.example/r", "ftp://127.0.0.1/r", "provider.example/r", ""] {
            assert!(!trusted(url), "{url}");
        }
    }

    #[test]
    fn rex_direct_url_is_appended_to_the_announce_list() {
        assert_eq!(announce_list(Some("http://10.0.0.1:32400"), Some("https://a.b.c:32400")).as_deref(),
                   Some("http://10.0.0.1:32400,https://a.b.c:32400"));
        assert_eq!(announce_list(None, Some("https://a.b.c:32400")).as_deref(), Some("https://a.b.c:32400"));
        assert_eq!(announce_list(None, None), None);
    }
}
