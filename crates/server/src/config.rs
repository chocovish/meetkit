//! Settings from environment variables.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use meetkit_core::{IceServers, NetConfig};
pub use meetkit_protocol::ServerRole as Role;
use meetkit_protocol::{IceServer, StorageTarget};
use meetkit_recorder::RecorderConfig;

const MIN_SECRET: usize = 32;
/// How long TURN credentials work. A client keeps a relay open past this, but can't start one.
const TURN_LIFETIME_SECS: u64 = 12 * 3_600;

/// API keys and their secrets.
#[derive(Clone, Default)]
pub struct Keys(Vec<(String, String)>);

impl Keys {
    pub fn new(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(pairs.into_iter().collect())
    }
    pub fn secret(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, s)| s.as_str())
    }
    pub fn first(&self) -> Option<(&str, &str)> {
        self.0.first().map(|(k, s)| (k.as_str(), s.as_str()))
    }
}

#[derive(Clone)]
pub struct Config {
    pub role: Role,
    pub bind: SocketAddr,
    pub keys: Keys,
    pub net: NetConfig,
    /// `host:port` of a TCP proxy in front of the media port. Looked up again every minute.
    pub tcp_advertise_host: Option<String>,
    pub udp_advertise_hosts: Vec<String>,
    pub workers: usize,
    pub auto_create: bool,
    pub static_ice_servers: Vec<IceServer>,
    pub turn_urls: Vec<String>,
    pub turn_secret: Option<String>,
    pub webhook_urls: Vec<String>,
    pub metrics_token: Option<String>,
    /// `None` turns recording and HLS off.
    pub recorder: Option<RecorderConfig>,
    /// How many videos to make at a time.
    pub compose_limit: usize,
    /// Where servers share the queue of videos to make.
    pub redis_url: Option<String>,
}

fn list(v: Option<String>) -> Vec<String> {
    let v = v.unwrap_or_default();
    v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(Into::into).collect()
}

fn is_off(v: &str) -> bool {
    matches!(v, "off" | "0" | "false" | "no")
}

impl Config {
    /// `get` reads one variable. `dev` allows starting without any.
    pub fn from_env(get: impl Fn(&str) -> Option<String>, dev: bool) -> Result<Self> {
        let get = |k: &str| get(k).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());

        let mut keys = vec![];
        for pair in list(get("MEETKIT_KEYS")) {
            let (key, secret) = pair.split_once(':').context("MEETKIT_KEYS must be key:secret")?;
            if secret.len() < MIN_SECRET {
                bail!("the secret for {key:?} in MEETKIT_KEYS needs at least {MIN_SECRET} characters");
            }
            keys.push((key.to_owned(), secret.to_owned()));
        }
        if keys.is_empty() {
            if !dev {
                bail!("set MEETKIT_KEYS to key:secret, or use --dev on your own machine");
            }
            keys.push(("devkey".into(), "secret".into()));
        }

        let role = match get("MEETKIT_ROLE").as_deref() {
            None | Some("all") => Role::All,
            Some("rtc") => Role::Rtc,
            Some("recorder") => Role::Recorder,
            Some(other) => bail!("MEETKIT_ROLE is all, rtc or recorder, not {other:?}"),
        };

        let ip: IpAddr = match get("MEETKIT_BIND_IP") {
            Some(v) => v.parse().context("MEETKIT_BIND_IP")?,
            None => Ipv4Addr::UNSPECIFIED.into(),
        };
        let port = |name: &str, default: u16| -> Result<Option<u16>> {
            match get(name) {
                Some(v) if is_off(&v) => Ok(None),
                Some(v) => Ok(Some(v.parse().with_context(|| name.to_owned())?)),
                None => Ok(Some(default)),
            }
        };
        // Railway tells us which port its proxy forwards to.
        let railway_tcp = get("RAILWAY_TCP_APPLICATION_PORT").and_then(|p| p.parse().ok());
        let on_railway = get("RAILWAY_ENVIRONMENT_NAME").is_some() || railway_tcp.is_some();
        let on_railway = on_railway && role != Role::Recorder;
        let http = port("PORT", 7880)?.context("PORT can't be off")?;
        let media = |port| if role == Role::Recorder { None } else { port };
        let tcp = media(port("MEETKIT_TCP_PORT", railway_tcp.unwrap_or(7881))?);
        let udp = media(port("MEETKIT_UDP_PORT", 7882)?);

        let public_ip = get("MEETKIT_PUBLIC_IP");
        let with_public_ip = |port: Option<u16>| match (&public_ip, port) {
            (Some(ip), Some(p)) if ip.contains(':') => vec![format!("[{ip}]:{p}")],
            (Some(ip), Some(p)) => vec![format!("{ip}:{p}")],
            _ => vec![],
        };
        let mut udp_advertise_hosts = list(get("MEETKIT_UDP_ADVERTISE"));
        if udp_advertise_hosts.is_empty() {
            udp_advertise_hosts = with_public_ip(udp);
        }
        if role == Role::Recorder {
            udp_advertise_hosts.clear();
        }
        let railway_proxy = match (get("RAILWAY_TCP_PROXY_DOMAIN"), get("RAILWAY_TCP_PROXY_PORT")) {
            (Some(domain), Some(port)) => Some(format!("{domain}:{port}")),
            _ => None,
        };
        let tcp_advertise_host =
            get("MEETKIT_TCP_ADVERTISE").or(railway_proxy).or_else(|| with_public_ip(tcp).pop());
        let tcp_advertise_host = tcp_advertise_host.filter(|_| role != Role::Recorder);
        if on_railway && tcp_advertise_host.is_none() {
            tracing::warn!("no TCP proxy found: add one to this service or browsers can't connect");
        }

        // Railway has no incoming UDP, so ask a STUN server which address our packets leave from
        // and contact browsers first.
        let stun_server = match get("MEETKIT_STUN_SERVER") {
            Some(v) if is_off(&v) => None,
            Some(v) => Some(v),
            None => on_railway.then(|| "stun.cloudflare.com:3478".to_owned()),
        };

        let static_ice_servers = match get("MEETKIT_ICE_SERVERS") {
            Some(json) => serde_json::from_str(&json).context("MEETKIT_ICE_SERVERS")?,
            None => vec![],
        };
        let turn_urls = list(get("MEETKIT_TURN_URLS"));
        let turn_secret = get("MEETKIT_TURN_SECRET");
        if turn_urls.is_empty() != turn_secret.is_none() {
            bail!("set both MEETKIT_TURN_URLS and MEETKIT_TURN_SECRET, or neither");
        }

        let recorder = match get("MEETKIT_RECORDING") {
            Some(v) if is_off(&v) => None,
            _ => Some(RecorderConfig { composed_elsewhere: role == Role::Rtc, ..recorder(&get)? }),
        };
        if get("MEETKIT_MAX_RECORDINGS").is_some() {
            bail!(
                "MEETKIT_MAX_RECORDINGS is gone, because recording takes next to no CPU now. Set \
                 MEETKIT_COMPOSE_LIMIT to how many videos to make at a time after the calls"
            );
        }
        let compose_limit =
            get("MEETKIT_COMPOSE_LIMIT").map_or(Ok(1), |v| v.parse()).context("MEETKIT_COMPOSE_LIMIT")?;
        if !(1..=1_000).contains(&compose_limit) {
            bail!(
                "MEETKIT_COMPOSE_LIMIT must be from 1 to 1000. To make no videos here, set MEETKIT_ROLE=rtc"
            );
        }
        let redis_url = get("MEETKIT_REDIS_URL");
        match (role, &recorder) {
            (Role::Recorder, None) => {
                bail!("MEETKIT_ROLE=recorder makes no sense with MEETKIT_RECORDING=off")
            }
            (Role::Recorder | Role::Rtc, Some(_)) if redis_url.is_none() => bail!(
                "MEETKIT_ROLE={} needs MEETKIT_REDIS_URL, where servers share the videos to make",
                if role == Role::Rtc { "rtc" } else { "recorder" }
            ),
            _ => {}
        }

        Ok(Self {
            role,
            bind: SocketAddr::new(ip, http),
            keys: Keys(keys),
            net: NetConfig {
                udp_bind: udp.map(|p| SocketAddr::new(ip, p)),
                tcp_bind: tcp.map(|p| SocketAddr::new(ip, p)),
                udp_advertise: vec![],
                tcp_advertise: vec![],
                stun_server,
            },
            tcp_advertise_host,
            udp_advertise_hosts,
            workers: get("MEETKIT_WORKERS").map_or(Ok(0), |v| v.parse()).context("MEETKIT_WORKERS")?,
            auto_create: get("MEETKIT_AUTO_CREATE").is_none_or(|v| !is_off(&v)),
            static_ice_servers,
            turn_urls,
            turn_secret,
            webhook_urls: list(get("MEETKIT_WEBHOOK_URLS")),
            metrics_token: get("MEETKIT_METRICS_TOKEN"),
            recorder,
            compose_limit,
            redis_url,
        })
    }

    pub(crate) fn ice_servers(&self) -> IceServers {
        let fixed = self.static_ice_servers.clone();
        let turn = self.turn_secret.clone().map(|s| (self.turn_urls.clone(), s));
        Arc::new(move |identity| {
            let mut servers = fixed.clone();
            if let Some((urls, secret)) = &turn {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                let expires = now + TURN_LIFETIME_SECS;
                servers.push(turn_credentials(urls, secret, expires, identity));
            }
            servers
        })
    }
}

fn recorder(get: &impl Fn(&str) -> Option<String>) -> Result<RecorderConfig> {
    let storage = match get("MEETKIT_S3_BUCKET") {
        None => StorageTarget::Local,
        Some(bucket) => {
            let need = |k: &str| get(k).with_context(|| format!("MEETKIT_S3_BUCKET also needs {k}"));
            StorageTarget::S3 {
                endpoint: need("MEETKIT_S3_ENDPOINT")?,
                bucket,
                region: get("MEETKIT_S3_REGION").unwrap_or_else(|| "auto".into()),
                access_key: need("MEETKIT_S3_ACCESS_KEY")?,
                secret_key: need("MEETKIT_S3_SECRET_KEY")?,
                path_style: get("MEETKIT_S3_PATH_STYLE").is_none_or(|v| !is_off(&v)),
            }
        }
    };
    let number = |k: &str, default: usize| -> Result<usize> {
        get(k).map_or(Ok(default), |v| v.parse()).with_context(|| k.to_owned())
    };
    Ok(RecorderConfig {
        storage,
        local_root: get("MEETKIT_RECORDING_DIR").unwrap_or_else(|| "recordings".into()).into(),
        asset_dir: get("MEETKIT_ASSET_DIR").map(Into::into),
        font_dir: get("MEETKIT_FONT_DIR").map(Into::into),
        encoder_threads: number("MEETKIT_ENCODER_THREADS", 1)?.clamp(1, 16) as u16,
        hls_base: get("MEETKIT_HLS_URL").unwrap_or_else(|| "/hls".into()).trim_end_matches('/').into(),
        composed_elsewhere: false,
    })
}

/// The scheme coturn calls `use-auth-secret`.
fn turn_credentials(urls: &[String], secret: &str, expires: u64, identity: &str) -> IceServer {
    // Identities may be personal and relays log usernames, so send a hash.
    let user = {
        use sha2::Digest;
        let hash = sha2::Sha256::digest(identity.as_bytes());
        hash[..6].iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let username = format!("{expires}:{user}");
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(username.as_bytes());
    IceServer {
        urls: urls.to_vec(),
        credential: Some(STANDARD.encode(mac.finalize().into_bytes())),
        username: Some(username),
    }
}

pub(crate) async fn resolve(host: &str) -> Result<Vec<SocketAddr>> {
    let mut addrs: Vec<_> =
        tokio::net::lookup_host(host).await.with_context(|| format!("looking up {host}"))?.collect();
    addrs.sort();
    addrs.dedup();
    if addrs.is_empty() {
        bail!("{host} has no address");
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn read(vars: &[(&str, &str)], dev: bool) -> Result<Config> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_env(|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()), dev)
    }

    #[test]
    fn keys_are_required_and_must_be_strong() {
        assert!(read(&[], false).is_err());
        assert!(read(&[("MEETKIT_KEYS", "k:short")], false).is_err());
        let c = read(&[("MEETKIT_KEYS", &format!("a:{SECRET}, b:{SECRET}x"))], false).unwrap();
        assert_eq!(c.keys.secret("b").unwrap().len(), 33);
        assert_eq!(c.keys.secret("c"), None);
        assert_eq!(read(&[], true).unwrap().keys.secret("devkey"), Some("secret"));
    }

    #[test]
    fn railway_is_detected() {
        let keys = format!("a:{SECRET}");
        let c = read(
            &[
                ("MEETKIT_KEYS", &keys),
                ("PORT", "8080"),
                ("RAILWAY_ENVIRONMENT_NAME", "production"),
                ("RAILWAY_TCP_PROXY_DOMAIN", "roundhouse.proxy.rlwy.net"),
                ("RAILWAY_TCP_PROXY_PORT", "11105"),
                ("RAILWAY_TCP_APPLICATION_PORT", "7000"),
            ],
            false,
        )
        .unwrap();
        assert_eq!(c.bind.port(), 8080);
        assert_eq!(c.net.tcp_bind.unwrap().port(), 7000);
        assert_eq!(c.tcp_advertise_host.as_deref(), Some("roundhouse.proxy.rlwy.net:11105"));
        assert!(c.net.stun_server.is_some());
    }

    #[test]
    fn a_public_ip_covers_both_transports_and_udp_can_be_turned_off() {
        let c = read(&[("MEETKIT_PUBLIC_IP", "1.2.3.4")], true).unwrap();
        assert_eq!(c.udp_advertise_hosts, ["1.2.3.4:7882"]);
        assert_eq!(c.tcp_advertise_host.as_deref(), Some("1.2.3.4:7881"));
        assert!(c.net.stun_server.is_none());
        let vars = [
            ("MEETKIT_PUBLIC_IP", "1.2.3.4"),
            ("MEETKIT_UDP_PORT", "off"),
            ("MEETKIT_TCP_ADVERTISE", "1.2.3.4:443"),
        ];
        let c = read(&vars, true).unwrap();
        assert!(c.net.udp_bind.is_none() && c.udp_advertise_hosts.is_empty());
        assert_eq!(c.tcp_advertise_host.as_deref(), Some("1.2.3.4:443"));
    }

    #[test]
    fn recording_storage() {
        let c = read(&[], true).unwrap();
        assert_eq!(c.recorder.unwrap().storage, StorageTarget::Local);
        assert!(read(&[("MEETKIT_RECORDING", "off")], true).unwrap().recorder.is_none());
        assert!(read(&[("MEETKIT_S3_BUCKET", "b")], true).is_err());
        let vars = [
            ("MEETKIT_S3_BUCKET", "b"),
            ("MEETKIT_S3_ENDPOINT", "https://s3.example.com"),
            ("MEETKIT_S3_ACCESS_KEY", "a"),
            ("MEETKIT_S3_SECRET_KEY", "s"),
        ];
        let c = read(&vars, true).unwrap().recorder.unwrap();
        assert!(matches!(c.storage, StorageTarget::S3 { path_style: true, .. }));
    }

    #[test]
    fn roles() {
        let redis = ("MEETKIT_REDIS_URL", "redis://localhost");
        let c = read(&[], true).unwrap();
        assert_eq!((c.role, c.compose_limit), (Role::All, 1));
        for role in ["rtc", "recorder"] {
            let e = read(&[("MEETKIT_ROLE", role)], true).err().unwrap().to_string();
            assert!(e.contains("MEETKIT_REDIS_URL"), "{e}");
        }
        assert!(read(&[("MEETKIT_ROLE", "rtc"), redis], true).unwrap().recorder.unwrap().composed_elsewhere);
        assert!(read(&[("MEETKIT_ROLE", "rtc"), ("MEETKIT_RECORDING", "off")], true).is_ok());
        let c = read(&[("MEETKIT_ROLE", "recorder"), ("MEETKIT_PUBLIC_IP", "1.2.3.4"), redis], true).unwrap();
        assert!(c.net.udp_bind.is_none() && c.net.tcp_bind.is_none() && c.tcp_advertise_host.is_none());
        assert!(read(&[("MEETKIT_ROLE", "both")], true).is_err());
        assert!(read(&[("MEETKIT_COMPOSE_LIMIT", "0")], true).is_err());
        let e = read(&[("MEETKIT_MAX_RECORDINGS", "4")], true).err().unwrap().to_string();
        assert!(e.contains("MEETKIT_COMPOSE_LIMIT"), "{e}");
    }

    #[test]
    fn turn_credentials_match_the_coturn_scheme() {
        let s = turn_credentials(&["turn:x".into()], "north", 1_433_895_918, "ann");
        let user = s.username.unwrap();
        assert!(user.starts_with("1433895918:") && !user.contains("ann"));
        // HMAC-SHA1 is 20 bytes, so 28 base64 characters.
        assert_eq!(s.credential.unwrap().len(), 28);
        assert!(read(&[("MEETKIT_TURN_URLS", "turn:x")], true).is_err());
    }
}
