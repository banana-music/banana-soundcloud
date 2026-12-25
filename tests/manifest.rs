//! Manifest and README checks against the host's add-on rules (docs/addons.md and SPEC section 2).

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

const MANIFEST: &str = include_str!("../addon.json");
const README: &str = include_str!("../README.md");
const CARGO: &str = include_str!("../Cargo.toml");
const DISCLAIMER: &str = "Unofficial. Use at your own risk.";

fn keys_of(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn manifest_has_exactly_the_documented_fields_and_values() {
    assert!(MANIFEST.len() <= 16 * 1024, "manifest at most 16 KiB");
    let value: Value = serde_json::from_str(MANIFEST).expect("valid JSON");
    assert_eq!(
        keys_of(&value),
        BTreeSet::from([
            "schema",
            "id",
            "name",
            "version",
            "kind",
            "description",
            "disclaimer",
            "homepage",
            "provider"
        ])
    );
    assert_eq!(value["schema"], 1);
    assert_eq!(value["id"], "soundcloud-web");
    assert_eq!(value["name"], "SoundCloud (unofficial)");
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["kind"], "provider");
    assert_eq!(
        value["description"],
        "Search and browse SoundCloud, or sign in to view your library."
    );
    assert_eq!(value["disclaimer"], DISCLAIMER);
    assert_eq!(
        value["homepage"],
        "https://github.com/banana-music/banana-soundcloud"
    );
    let provider = &value["provider"];
    assert_eq!(
        keys_of(provider),
        BTreeSet::from(["source", "executable", "capabilities"])
    );
    assert_eq!(provider["source"], "soundcloud");
    assert_eq!(provider["executable"], "bin/banana-soundcloud.exe");
    assert_eq!(
        provider["capabilities"],
        serde_json::json!([
            "search",
            "catalogSearch",
            "resolve",
            "browse",
            "browseTracks",
            "related",
            "account",
            "library",
            "home"
        ])
    );
}

#[test]
fn manifest_text_and_paths_follow_the_host_limits() {
    let value: Value = serde_json::from_str(MANIFEST).unwrap();
    let id = value["id"].as_str().unwrap();
    assert!((1..=40).contains(&id.len()));
    assert!(id.bytes().next().unwrap().is_ascii_lowercase() || id.as_bytes()[0].is_ascii_digit());
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    );
    let name = value["name"].as_str().unwrap().trim();
    assert!((1..=60).contains(&name.chars().count()));
    let version = value["version"].as_str().unwrap();
    assert!((1..=20).contains(&version.len()));
    assert!(
        version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    );
    let description = value["description"].as_str().unwrap();
    assert!((1..=300).contains(&description.chars().count()));
    let disclaimer = value["disclaimer"].as_str().unwrap();
    assert!((1..=600).contains(&disclaimer.chars().count()));
    let homepage = value["homepage"].as_str().unwrap();
    assert!(homepage.len() <= 200 && homepage.starts_with("https://"));
    let source = value["provider"]["source"].as_str().unwrap();
    let source_bytes = source.as_bytes();
    assert!((2..=24).contains(&source_bytes.len()));
    assert!(source_bytes[0].is_ascii_lowercase());
    assert!(
        source_bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    );
    let executable = value["provider"]["executable"].as_str().unwrap();
    assert!(executable.len() <= 200 && executable.to_ascii_lowercase().ends_with(".exe"));
    assert!(
        !executable.contains(':') && !executable.contains("..") && !executable.starts_with('/')
    );
    assert!(
        Path::new(executable)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    );
    let capabilities = value["provider"]["capabilities"].as_array().unwrap();
    assert!(!capabilities.is_empty());
    assert!(capabilities.iter().all(|c| {
        matches!(
            c.as_str(),
            Some(
                "search"
                    | "catalogSearch"
                    | "resolve"
                    | "browse"
                    | "browseTracks"
                    | "related"
                    | "play"
                    | "account"
                    | "library"
                    | "home"
            )
        )
    }));
}

#[test]
fn manifest_version_matches_the_crate_version() {
    let value: Value = serde_json::from_str(MANIFEST).unwrap();
    let version = value["version"].as_str().unwrap();
    assert!(
        CARGO.contains(&format!("version = \"{version}\"")),
        "Cargo.toml carries the manifest version"
    );
    assert!(CARGO.contains("name = \"banana-soundcloud\""));
}

#[test]
fn readme_leads_with_the_disclaimer_and_says_playback_is_the_widgets() {
    let first = README.lines().next().unwrap_or("");
    assert_eq!(first, DISCLAIMER, "the disclaimer is the first line");
    let lower = README.to_ascii_lowercase();
    assert!(
        lower.contains("widget"),
        "README says playback stays in the official widget"
    );
    assert!(lower.contains("no audio") || lower.contains("handles no audio"));
    assert!(lower.contains("cargo test") && lower.contains("cargo clippy"));
    assert!(
        !README.contains('\u{2014}') && !README.contains('\u{2013}'),
        "no em or en dashes"
    );
}

fn assert_all_uses_pinned_to_sha(workflow: &str, name: &str) {
    let mut found = 0;
    for line in workflow.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("- uses:")
            .or_else(|| trimmed.strip_prefix("uses:"));
        let Some(rest) = rest else { continue };
        let target = rest.split('#').next().unwrap_or("").trim();
        let Some((_, sha)) = target.rsplit_once('@') else {
            panic!("{name}: uses line missing @<40-hex-sha>: {target}");
        };
        assert!(
            sha.len() == 40
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{name}: action ref is not a 40-char lowercase hex SHA: {target}"
        );
        found += 1;
    }
    assert!(found > 0, "{name}: expected at least one uses: line");
}

#[test]
fn workflows_keep_live_calls_out_of_ci_and_sign_only_on_tags() {
    let ci = include_str!("../.github/workflows/ci.yml");
    let release = include_str!("../.github/workflows/release.yml");
    assert_all_uses_pinned_to_sha(ci, "ci.yml");
    assert_all_uses_pinned_to_sha(release, "release.yml");
    for needle in [
        "cargo fmt",
        "cargo clippy",
        "cargo test",
        "node --test tools/release-tools.test.mjs",
        "windows-latest",
        "macos-15",
        "bash scripts/build-macos.sh",
        "persist-credentials: false",
    ] {
        assert!(ci.contains(needle), "CI runs {needle}");
    }
    assert!(
        !ci.contains("ignore"),
        "CI does not run the ignored live test"
    );
    assert!(release.contains("tags:") && release.contains("v*"));
    assert!(release.contains("cargo test --locked"));
    assert!(release.contains("environment: release-sign"));
    assert!(release.contains("BANANA_ADDON_SIGNING_KEY"));
    assert!(release.contains("BANANA_ADDON_PUBLIC_KEY"));
    assert!(release.contains("--require-public-key"));
    assert!(release.contains("--draft"));
    assert!(release.contains("persist-credentials: false"));
    assert!(release.contains("banana-addon.json.sig"));
    let (builds, signing) = release.split_once("\n  release:").expect("a release job");
    assert!(
        !builds.contains("secrets."),
        "the jobs that build get no secret"
    );
    assert!(
        signing.contains("needs: [build, build-macos]"),
        "neither system is released without the other"
    );
    for list in ["banana-addon.json", "banana-addon-macos.json"] {
        let sign = format!(
            "run: node tools/sign-index.mjs dist/{list} dist/{list}.sig --require-public-key"
        );
        assert!(
            signing.lines().any(|line| line.trim() == sign),
            "{list} is signed and checked"
        );
    }
    assert!(Path::new("scripts/build-macos.sh").is_file());
    assert!(Path::new("rust-toolchain.toml").is_file());
    assert!(Path::new("tools/release-tools.test.mjs").is_file());
    let upload = release
        .lines()
        .find(|line| line.trim_start().starts_with("gh release create "))
        .expect("the step that makes the draft");
    for asset in [
        "dist/bin/banana-soundcloud.exe",
        "dist/addon.json",
        "dist/banana-addon.json",
        "dist/banana-addon.json.sig",
        "dist/bin/banana-soundcloud-macos",
        "dist/addon-macos.json",
        "dist/banana-addon-macos.json",
        "dist/banana-addon-macos.json.sig",
    ] {
        assert!(
            upload.split(' ').any(|word| word == asset),
            "the release has {asset}"
        );
    }
}
