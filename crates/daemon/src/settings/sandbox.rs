//! Per-account sandbox network state: the egress mode of the
//! account's agent computer and the domain allowlist the
//! restricted mode enforces through its 3proxy container.
//!
//! Stored beside the account's MCP definitions
//! (`accounts/<account>/sandbox.yaml`, same transactional atomic
//! write). A missing file is the default state: network off, the
//! seeded allowlist below. The seed is deliberately broad — OS
//! update mirrors, language package registries, container
//! registries, VCS hosts, AI/provider APIs and the everyday
//! reference sites — because "restricted" must still let an agent
//! do ordinary development work; anything else an account needs
//! it adds itself.

#[cfg(test)]
use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

/// The sandbox egress modes: nothing, allowlisted, everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxNetworkMode {
    Off,
    Restricted,
    Open,
}

impl SandboxNetworkMode {
    /// Parses the stored (and wire) spelling.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "restricted" => Some(Self::Restricted),
            "open" => Some(Self::Open),
            _ => None,
        }
    }

    /// The stored (and wire) spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Restricted => "restricted",
            Self::Open => "open",
        }
    }
}

/// One account's sandbox network state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxState {
    pub network: SandboxNetworkMode,
    pub allowlist: Vec<String>,
}

impl Default for SandboxState {
    fn default() -> Self {
        Self {
            network: SandboxNetworkMode::Off,
            allowlist: default_allowlist(),
        }
    }
}

/// The account's sandbox file, beside its MCP definitions.
fn account_file(data_dir: &Path, account_id: &str) -> std::path::PathBuf {
    data_dir
        .join("accounts")
        .join(account_id)
        .join("sandbox.yaml")
}

fn parse_yaml(text: &str) -> Result<Value, String> {
    serde_saphyr::from_str_with_options(text, serde_saphyr::options! { strict_booleans: true })
        .map_err(|error| error.to_string())
}

/// Parses one stored allowlist entry: an optional `*.` prefix over a
/// plain multi-label domain. Returns the normalized entry.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let bare = trimmed.strip_prefix("*.").unwrap_or(&trimmed);
    if bare.is_empty() || bare.len() > 253 {
        return None;
    }
    if bare.split('.').any(|label| {
        label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    }) {
        return None;
    }
    Some(trimmed)
}

fn load_unlocked(data_dir: &Path, account_id: &str) -> Result<SandboxState, String> {
    let path = account_file(data_dir, account_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SandboxState::default());
        }
        Err(error) => return Err(error.to_string()),
    };
    if text.trim().is_empty() {
        return Ok(SandboxState::default());
    }
    let parsed = parse_yaml(&text)?;
    if parsed.is_null() {
        return Ok(SandboxState::default());
    }
    let Some(record) = parsed.as_object() else {
        return Err(format!("{} must be a mapping", path.display()));
    };
    for key in record.keys() {
        if key != "network" && key != "allowlist" {
            return Err(format!(
                "{}: \"{key}\" is not a sandbox setting",
                path.display()
            ));
        }
    }
    let network = match record.get("network") {
        None | Some(Value::Null) => SandboxNetworkMode::Off,
        Some(Value::String(text)) => SandboxNetworkMode::parse(text).ok_or_else(|| {
            format!(
                "{}: network must be off, restricted, or open",
                path.display()
            )
        })?,
        Some(_) => {
            return Err(format!(
                "{}: network must be off, restricted, or open",
                path.display()
            ));
        }
    };
    let mut allowlist = Vec::new();
    match record.get("allowlist") {
        None | Some(Value::Null) => allowlist = default_allowlist(),
        Some(Value::Array(items)) => {
            for item in items {
                match item.as_str().and_then(normalize_domain) {
                    Some(domain) => {
                        if !allowlist.contains(&domain) {
                            allowlist.push(domain);
                        }
                    }
                    None => {
                        eprintln!(
                            "openbutlerd: sandbox allowlist entry in {} skipped: not a domain name",
                            path.display()
                        );
                    }
                }
            }
        }
        Some(_) => return Err(format!("{}: allowlist must be a list", path.display())),
    }
    Ok(SandboxState { network, allowlist })
}

/// The account's sandbox state, read under the settings transaction
/// lock. A missing file is the default state (off + seeded list).
pub fn load_account_sandbox(data_dir: &Path, account_id: &str) -> Result<SandboxState, String> {
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    load_unlocked(data_dir, account_id)
}

fn save_unlocked(data_dir: &Path, account_id: &str, state: &SandboxState) -> Result<(), String> {
    let dir = data_dir.join("accounts").join(account_id);
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let value = serde_json::json!({
        "network": state.network.as_str(),
        "allowlist": state.allowlist,
    });
    let text = serde_saphyr::to_string_with_options(
        &value,
        serde_saphyr::ser_options! {
            indent_step: 2,
            folded_wrap_chars: 120,
        },
    )
    .map_err(|error| error.to_string())?;
    let staging = dir.join("sandbox.yaml.tmp");
    std::fs::write(&staging, text).map_err(|error| error.to_string())?;
    std::fs::rename(&staging, account_file(data_dir, account_id)).map_err(|error| error.to_string())
}

/// Writes the account's sandbox state atomically (staging + rename)
/// under the settings transaction lock.
pub fn save_account_sandbox(
    data_dir: &Path,
    account_id: &str,
    state: &SandboxState,
) -> Result<(), String> {
    let _lock = super::transaction::acquire(data_dir, super::transaction::default_wait())
        .map_err(|error| error.to_string())?;
    save_unlocked(data_dir, account_id, state)
}

/// Adds one domain (normalized) to an allowlist in place; returns
/// false when it was already there.
pub fn allowlist_add(state: &mut SandboxState, domain: &str) -> bool {
    match normalize_domain(domain) {
        Some(domain) if !state.allowlist.contains(&domain) => {
            state.allowlist.push(domain);
            true
        }
        _ => false,
    }
}

/// Removes one domain from an allowlist in place; returns false
/// when it was not there.
pub fn allowlist_remove(state: &mut SandboxState, domain: &str) -> bool {
    match normalize_domain(domain) {
        Some(domain) => {
            let before = state.allowlist.len();
            state.allowlist.retain(|entry| entry != &domain);
            state.allowlist.len() != before
        }
        None => false,
    }
}

/// The proxy environment a restricted sandbox's shell and stdio
/// servers inherit: every well-behaved client (apt, npm, pip,
/// curl) honors these; the internal network has no other route.
pub fn proxy_env(account_id: &str) -> Vec<String> {
    let proxy = format!("http://{}:3128", crate::sandbox::proxy_name(account_id));
    vec![
        format!("HTTP_PROXY={proxy}"),
        format!("HTTPS_PROXY={proxy}"),
        format!("http_proxy={proxy}"),
        format!("https_proxy={proxy}"),
        "NO_PROXY=localhost,127.0.0.1".to_owned(),
        "no_proxy=localhost,127.0.0.1".to_owned(),
    ]
}

/// The 3proxy configuration for one account: IP-only auth (the
/// private network is the identity — only this account's box can
/// reach the listener), one allow rule per chunk of allowlist
/// patterns, then deny everything else. A bare entry matches the
/// host and its subdomains; a `*.` entry matches subdomains only,
/// exactly as written. Ports are pinned to 80/443: an allowlisted
/// name is a web endpoint, and an open port field would let the
/// agent reach arbitrary services on allowlisted hosts.
pub fn proxy_config(allowlist: &[String]) -> String {
    let mut patterns: Vec<String> = Vec::new();
    for entry in allowlist {
        if let Some(domain) = entry.strip_prefix("*.") {
            patterns.push(entry.clone());
            patterns.push(domain.to_owned());
        } else {
            patterns.push(entry.clone());
            patterns.push(format!("*.{entry}"));
        }
    }
    let mut out = String::from(
        "# generated by openbutlerd from the account sandbox allowlist; do not edit\n\
         auth iponly\n",
    );
    for chunk in patterns.chunks(16) {
        out.push_str(&format!("allow * * {} 80,443 *\n", chunk.join(",")));
    }
    out.push_str("deny *\nflush\nproxy -p3128\n");
    out
}

/// The seeded allowlist every account starts from: OS update
/// mirrors, language registries, container registries, VCS hosts,
/// provider APIs and everyday reference sites. Sorted, unique;
/// the test suite pins the floor.
pub fn default_allowlist() -> Vec<String> {
    DEFAULT_ALLOWLIST.iter().map(|d| (*d).to_owned()).collect()
}

const DEFAULT_ALLOWLIST: &[&str] = &[
    "*.amazonaws.com",
    "*.atlassian.net",
    "*.ingest.sentry.io",
    "*.openai.azure.com",
    "accounts.google.com",
    "ai.azure.com",
    "aiplatform.googleapis.com",
    "alpinelinux.org",
    "angular.dev",
    "api.ai21.com",
    "api.anthropic.com",
    "api.assemblyai.com",
    "api.binance.com",
    "api.binance.us",
    "api.browserbase.com",
    "api.clerk.com",
    "api.cohere.com",
    "api.coinbase.com",
    "api.coingecko.com",
    "api.crossref.org",
    "api.deepgram.com",
    "api.deepinfra.com",
    "api.deepl.com",
    "api.deepseek.com",
    "api.duckduckgo.com",
    "api.e2b.app",
    "api.elevenlabs.io",
    "api.exa.ai",
    "api.figma.com",
    "api.firecrawl.dev",
    "api.fireworks.ai",
    "api.github.com",
    "api.groq.com",
    "api.jina.ai",
    "api.kraken.com",
    "api.lemonsqueezy.com",
    "api.linear.app",
    "api.mailgun.net",
    "api.mainnet-beta.solana.com",
    "api.mapbox.com",
    "api.metacpan.org",
    "api.mistral.ai",
    "api.mixpanel.com",
    "api.modal.com",
    "api.newsapi.org",
    "api.notion.com",
    "api.novita.ai",
    "api.nuget.org",
    "api.open-meteo.com",
    "api.openai.com",
    "api.openalex.org",
    "api.openweathermap.org",
    "api.paddle.com",
    "api.paypal.com",
    "api.perplexity.ai",
    "api.pexels.com",
    "api.pinecone.io",
    "api.pixabay.com",
    "api.polar.sh",
    "api.portkey.ai",
    "api.postmarkapp.com",
    "api.replicate.com",
    "api.resend.com",
    "api.runwayml.com",
    "api.scraperapi.com",
    "api.sdkman.io",
    "api.search.brave.com",
    "api.semanticscholar.org",
    "api.sendgrid.com",
    "api.smith.langchain.com",
    "api.stability.ai",
    "api.stripe.com",
    "api.stytch.com",
    "api.supabase.com",
    "api.tavily.com",
    "api.telegram.org",
    "api.together.xyz",
    "api.twilio.com",
    "api.unsplash.com",
    "api.voyageai.com",
    "api.workos.com",
    "api.x.ai",
    "api2.amplitude.com",
    "apt.armbian.com",
    "archive.kernel.org",
    "archive.org",
    "archive.ubuntu.com",
    "archlinux.org",
    "arxiv.org",
    "asia.gcr.io",
    "askubuntu.com",
    "assemblyai.com",
    "astral.sh",
    "astro.build",
    "auth.docker.io",
    "bitbucket.org",
    "blender.org",
    "browserbase.com",
    "builds.dotnet.microsoft.com",
    "bun.sh",
    "busybox.net",
    "cdn-lfs.huggingface.co",
    "cdn.cocoapods.org",
    "cdn.jsdelivr.net",
    "cdn.kernel.org",
    "cdn.openbsd.org",
    "cdn.sstatic.net",
    "cdnjs.cloudflare.com",
    "centos.org",
    "checkout.stripe.com",
    "clerk.com",
    "clojars.org",
    "clojure.org",
    "cloud.r-project.org",
    "cloudflare-dns.com",
    "codeberg.org",
    "codeload.github.com",
    "commons.wikimedia.org",
    "cran.r-project.org",
    "crates.io",
    "d3js.org",
    "dart.dev",
    "deb.debian.org",
    "debian.org",
    "deepgram.com",
    "deepinfra.com",
    "deepseek.com",
    "deno.com",
    "developer.mozilla.org",
    "devuan.org",
    "digitalocean.com",
    "discord.com",
    "dl-cdn.alpinelinux.org",
    "dl.armbian.com",
    "dl.deno.land",
    "dl.google.com",
    "dl.rockylinux.org",
    "dns.google",
    "docs.rs",
    "download.docker.com",
    "download.fedoraproject.org",
    "download.freebsd.org",
    "download.openwrt.org",
    "download.proxmox.com",
    "downloads.haskell.org",
    "downloads.rust-lang.org",
    "duckduckgo.com",
    "e2b.app",
    "electronjs.org",
    "elevenlabs.io",
    "elixir-lang.org",
    "elm-lang.org",
    "en.wikipedia.org",
    "erlang.org",
    "esm.sh",
    "eth.llamarpc.com",
    "eu.gcr.io",
    "eu.posthog.com",
    "eutils.ncbi.nlm.nih.gov",
    "exa.ai",
    "export.arxiv.org",
    "fedoraproject.org",
    "figma.com",
    "files.pythonhosted.org",
    "firecrawl.dev",
    "firestore.googleapis.com",
    "fireworks.ai",
    "flutter.dev",
    "fly.io",
    "fonts.googleapis.com",
    "fonts.gstatic.com",
    "formulae.brew.sh",
    "freebsd.org",
    "ftp.fau.de",
    "ftp.gnu.org",
    "ftp.halifax.rwth-aachen.de",
    "ftp.kernel.org",
    "ftp.netbsd.org",
    "gateway.helicone.ai",
    "gcr.io",
    "generativelanguage.googleapis.com",
    "gentoo.org",
    "getbootstrap.com",
    "ghcr.io",
    "gimp.org",
    "gist.githubusercontent.com",
    "git.kernel.org",
    "github.com",
    "gitlab.com",
    "gleam.run",
    "gnews.io",
    "gnu.org",
    "go.dev",
    "godotengine.org",
    "golang.org",
    "google.serper.dev",
    "goproxy.cn",
    "goproxy.io",
    "graph.microsoft.com",
    "groovy-lang.org",
    "hackage.haskell.org",
    "haskell.org",
    "helicone.ai",
    "heroku.com",
    "hetzner.com",
    "hex.pm",
    "html.duckduckgo.com",
    "huggingface.co",
    "identitytoolkit.googleapis.com",
    "idris-lang.org",
    "index.crates.io",
    "index.rubygems.org",
    "inkscape.org",
    "integrate.api.nvidia.com",
    "jina.ai",
    "jquery.com",
    "julialang.org",
    "kernel.org",
    "kotlinlang.org",
    "libreoffice.org",
    "linear.app",
    "lite.duckduckgo.com",
    "login.microsoftonline.com",
    "mainnet.infura.io",
    "management.azure.com",
    "manjaro.org",
    "mcr.microsoft.com",
    "micro.mamba.pm",
    "mirror.aarnet.edu.au",
    "mirror.clarkson.edu",
    "mirror.csclub.uwaterloo.ca",
    "mirror.ctan.org",
    "mirror.rackspace.com",
    "mirror.stream.centos.org",
    "mirrors.163.com",
    "mirrors.aliyun.com",
    "mirrors.almalinux.org",
    "mirrors.bfsu.edu.cn",
    "mirrors.cloud.tencent.com",
    "mirrors.dotsrc.org",
    "mirrors.edge.kernel.org",
    "mirrors.fedoraproject.org",
    "mirrors.gnu.org",
    "mirrors.kernel.org",
    "mirrors.nju.edu.cn",
    "mirrors.ocf.berkeley.edu",
    "mirrors.pku.edu.cn",
    "mirrors.rit.edu",
    "mirrors.sjtug.sjtu.edu.cn",
    "mirrors.tuna.tsinghua.edu.cn",
    "mirrors.ustc.edu.cn",
    "mirrors.zju.edu.cn",
    "mirrorservice.org",
    "modal.com",
    "mozilla.org",
    "musl.libc.org",
    "netlify.com",
    "nextjs.org",
    "nodejs.org",
    "nominatim.openstreetmap.org",
    "notion.so",
    "novita.ai",
    "nuget.org",
    "nuxt.com",
    "nvidia.com",
    "oauth2.googleapis.com",
    "objects.githubusercontent.com",
    "ocaml.org",
    "one.one.one.one",
    "opam.ocaml.org",
    "open-meteo.com",
    "openlibrary.org",
    "openrouter.ai",
    "opensuse.org",
    "overpass-api.de",
    "ovhcloud.com",
    "package.elm-lang.org",
    "packagist.org",
    "perplexity.ai",
    "pexels.com",
    "pinecone.io",
    "pixabay.com",
    "pkg.freebsd.org",
    "pkg.julialang.org",
    "plausible.io",
    "plugins.gradle.org",
    "portkey.ai",
    "ports.ubuntu.com",
    "pro-api.coinmarketcap.com",
    "production.cloudflare.docker.com",
    "pub.dev",
    "public.ecr.aws",
    "purescript.org",
    "pypi.org",
    "python.org",
    "quay.io",
    "r.jina.ai",
    "racket-lang.org",
    "railway.app",
    "raw.githubusercontent.com",
    "react.dev",
    "registry-1.docker.io",
    "registry.k8s.io",
    "registry.npmjs.org",
    "registry.npmmirror.com",
    "registry.yarnpkg.com",
    "render.com",
    "replicate.com",
    "repo-default.voidlinux.org",
    "repo.almalinux.org",
    "repo.clojars.org",
    "repo.hex.pm",
    "repo.huaweicloud.com",
    "repo.maven.apache.org",
    "repo.packagist.org",
    "repo1.maven.org",
    "rescript-lang.org",
    "rockylinux.org",
    "rpc.ankr.com",
    "rubygems.org",
    "runwayml.com",
    "rust-lang.org",
    "rustup.rs",
    "s.jina.ai",
    "s3.amazonaws.com",
    "scala-lang.org",
    "scaleway.com",
    "search.brave.com",
    "search.maven.org",
    "securetoken.googleapis.com",
    "security.debian.org",
    "security.ubuntu.com",
    "sentry.io",
    "serper.dev",
    "services.gradle.org",
    "signal.org",
    "slack.com",
    "slackware.com",
    "sourceware.org",
    "stability.ai",
    "stackoverflow.com",
    "static.crates.io",
    "static.rust-lang.org",
    "storage.googleapis.com",
    "sts.amazonaws.com",
    "sum.golang.org",
    "supabase.co",
    "superuser.com",
    "svelte.dev",
    "swift.org",
    "tailwindcss.com",
    "tauri.app",
    "tavily.com",
    "telegram.org",
    "test.pypi.org",
    "threejs.org",
    "tile.openstreetmap.org",
    "together.ai",
    "translate.googleapis.com",
    "ubuntu.com",
    "unix.stackexchange.com",
    "unpkg.com",
    "unsplash.com",
    "upcloud.com",
    "upload.wikimedia.org",
    "us.gcr.io",
    "us.posthog.com",
    "vercel.com",
    "vite.dev",
    "vitest.dev",
    "voidlinux.org",
    "voyageai.com",
    "vuejs.org",
    "vultr.com",
    "web.archive.org",
    "wikidata.org",
    "wttr.in",
    "www.bing.com",
    "www.cpan.org",
    "www.freebsd.org",
    "www.gnu.org",
    "www.google.com",
    "www.gutenberg.org",
    "www.python.org",
    "x.ai",
    "ziglang.org",
];

/// The seeded domains as a set (tests pin the floor and uniqueness).
#[cfg(test)]
fn default_allowlist_set() -> BTreeSet<&'static str> {
    DEFAULT_ALLOWLIST.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn the_seed_allowlist_is_broad_sorted_and_unique() {
        assert!(
            DEFAULT_ALLOWLIST.len() >= 200,
            "seed carries at least 200 domains, has {}",
            DEFAULT_ALLOWLIST.len()
        );
        assert_eq!(
            default_allowlist_set().len(),
            DEFAULT_ALLOWLIST.len(),
            "no duplicates"
        );
        let mut sorted = DEFAULT_ALLOWLIST.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted.as_slice(), DEFAULT_ALLOWLIST, "seed held sorted");
        for entry in DEFAULT_ALLOWLIST {
            assert!(
                normalize_domain(entry).is_some(),
                "seed entry {entry} is a valid domain"
            );
        }
    }

    #[test]
    fn a_missing_file_is_the_default_state_and_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "ob-sandbox-state-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let state = load_account_sandbox(&dir, "usr-1").expect("default load");
        assert_eq!(state.network, SandboxNetworkMode::Off);
        assert_eq!(state.allowlist, default_allowlist());

        let mut edited = state.clone();
        edited.network = SandboxNetworkMode::Restricted;
        assert!(allowlist_add(&mut edited, "Example.COM"));
        assert!(allowlist_add(&mut edited, "*.example.org"));
        assert!(!allowlist_add(&mut edited, "example.com"));
        assert!(allowlist_remove(&mut edited, "example.com"));
        save_account_sandbox(&dir, "usr-1", &edited).expect("save");
        let loaded = load_account_sandbox(&dir, "usr-1").expect("reload");
        assert_eq!(loaded, edited);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proxy_config_denies_everything_but_the_allowlist() {
        let config = proxy_config(&["registry.npmjs.org".to_owned(), "*.github.com".to_owned()]);
        assert!(config.contains("auth iponly"), "{config}");
        assert!(config.contains("registry.npmjs.org"), "{config}");
        assert!(
            config.contains("*.npmjs.org") || config.contains("*.registry.npmjs.org"),
            "{config}"
        );
        assert!(config.contains("*.github.com"), "{config}");
        assert!(config.contains("deny *"), "{config}");
        assert!(
            config.contains(" 80,443 "),
            "ports pinned to web ports: {config}"
        );
        assert!(config.contains("proxy -p3128"), "{config}");
    }

    #[test]
    fn proxy_env_points_at_the_account_proxy() {
        let env = proxy_env("usr-1");
        assert!(
            env.contains(&"HTTP_PROXY=http://openbutler-proxy-usr-1:3128".to_owned()),
            "{env:?}"
        );
        assert!(env.iter().any(|entry| entry.starts_with("NO_PROXY=")));
    }
}
