//! Helm releases, read from where Helm actually keeps them.
//!
//! Helm 3 stores each revision as a Secret of type `helm.sh/release.v1`, labelled
//! `owner=helm`. The payload is the release object, gzipped and then base64'd
//! (twice: once by Helm, once by the Secret's own `data` field). Cairn reads the
//! same way `helm list` does — no Helm binary, no Helm storage driver:

use std::io::Read;

use base64::Engine as _;
use serde_json::Value;

use crate::object::{Resource, jint, jstr};

/// One Helm revision, flattened to what a list needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub name: String,
    pub namespace: String,
    pub revision: i64,
    pub status: String,
    pub chart: String,
    pub chart_version: String,
    pub app_version: String,
    pub updated: String,
    pub description: String,
}

impl Release {
    /// A short status suitable for a table cell.
    pub fn short_status(&self) -> &str {
        self.status
            .strip_prefix("pending-")
            .unwrap_or(&self.status)
    }

    pub fn is_healthy(&self) -> bool {
        self.status == "deployed"
    }

    /// `deployed` is green, `failed` red, everything in flight amber.
    pub fn severity(&self) -> u8 {
        match self.status.as_str() {
            "deployed" => 0,
            "failed" | "superseded" => 2,
            _ => 1,
        }
    }
}

/// Decode a Secret into a release, if it is one.
pub fn release_from_secret(secret: &Resource) -> Option<Release> {
    if jstr(&secret.raw, "type") != Some("helm.sh/release.v1") {
        return None;
    }
    let encoded = jstr(&secret.raw, "data.release")?;
    let gzipped = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let mut decoder = flate2::read::GzDecoder::new(gzipped.as_slice());
    let mut json = String::new();
    decoder.read_to_string(&mut json).ok()?;
    let value: Value = serde_json::from_str(&json).ok()?;

    let name = jstr(&value, "name")
        .map(|s| s.to_string())
        .or_else(|| secret.name.split('.').next().map(|s| s.to_string()))?;
    let namespace = jstr(&value, "namespace")
        .map(|s| s.to_string())
        .or_else(|| secret.namespace.clone())
        .unwrap_or_default();

    Some(Release {
        name,
        namespace,
        revision: jint(&value, "version").unwrap_or(1),
        status: jstr(&value, "info.status").unwrap_or("unknown").to_string(),
        chart: jstr(&value, "chart.metadata.name")
            .unwrap_or("—")
            .to_string(),
        chart_version: jstr(&value, "chart.metadata.version")
            .unwrap_or("—")
            .to_string(),
        app_version: jstr(&value, "chart.metadata.appVersion")
            .unwrap_or("—")
            .to_string(),
        updated: jstr(&value, "info.last_deployed")
            .or_else(|| jstr(&value, "info.first_deployed"))
            .unwrap_or("")
            .to_string(),
        description: jstr(&value, "info.description")
            .unwrap_or("")
            .to_string(),
    })
}

/// Every revision of every release, newest first. `releases()` collapses this
/// to one row per release; rollback needs the full history to name a target.
pub fn history(secrets: &[Resource]) -> Vec<Release> {
    let mut all: Vec<Release> = secrets.iter().filter_map(release_from_secret).collect();
    all.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.namespace.cmp(&b.namespace))
            .then(b.revision.cmp(&a.revision))
    });
    all
}

/// Every release in a set of objects, newest revision per release+namespace only.
pub fn releases(secrets: &[Resource]) -> Vec<Release> {
    let mut all: Vec<Release> = secrets.iter().filter_map(release_from_secret).collect();
    all.sort_by(|a, b| a.name.cmp(&b.name).then(b.revision.cmp(&a.revision)));
    all.dedup_by(|a, b| a.name == b.name && a.namespace == b.namespace);
    all.sort_by(|a, b| b.updated.cmp(&a.updated));
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Build the Secret Helm would write for a release.
    pub fn secret_for(release: Value) -> Resource {
        let json = serde_json::to_vec(&release).unwrap();
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&json).unwrap();
        let gzipped = encoder.finish().unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(gzipped);
        let name = format!(
            "sh.helm.release.v1.{}.v{}",
            release["name"].as_str().unwrap(),
            release["version"].as_i64().unwrap_or(1)
        );
        let namespace = release["namespace"].as_str().unwrap_or("default");
        let secret = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": name, "namespace": namespace, "uid": name, "creationTimestamp": "2026-11-20T10:00:00Z"},
            "type": "helm.sh/release.v1",
            "data": {"release": encoded},
        });
        Resource::parse("Secret", secret).unwrap()
    }

    fn sample(name: &str, revision: i64, status: &str) -> Value {
        serde_json::json!({
            "name": name,
            "namespace": "payments",
            "version": revision,
            "info": {"status": status, "last_deployed": "2026-11-20T10:00:00Z", "description": "Upgrade complete"},
            "chart": {"metadata": {"name": "ledger", "version": "1.4.2", "appVersion": "3.1.7"}}
        })
    }

    #[test]
    fn a_release_round_trips_through_a_secret() {
        let secret = secret_for(sample("ledger", 3, "deployed"));
        let release = release_from_secret(&secret).expect("a release");
        assert_eq!(release.name, "ledger");
        assert_eq!(release.namespace, "payments");
        assert_eq!(release.revision, 3);
        assert_eq!(release.status, "deployed");
        assert_eq!(release.chart, "ledger");
        assert_eq!(release.chart_version, "1.4.2");
        assert_eq!(release.app_version, "3.1.7");
        assert!(release.is_healthy());
        assert_eq!(release.severity(), 0);
    }

    #[test]
    fn a_plain_secret_is_not_a_release() {
        let secret = Resource::parse(
            "Secret",
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"name": "db-credentials", "namespace": "payments"},
                "type": "Opaque",
                "data": {"password": "aHVudGVyMg=="},
            }),
        )
        .unwrap();
        assert!(release_from_secret(&secret).is_none());
    }

    #[test]
    fn only_the_newest_revision_of_a_release_is_listed() {
        let secrets = vec![
            secret_for(sample("ledger", 1, "superseded")),
            secret_for(sample("ledger", 2, "superseded")),
            secret_for(sample("ledger", 3, "deployed")),
        ];
        let list = releases(&secrets);
        assert_eq!(list.len(), 1, "three revisions, one release");
        assert_eq!(list[0].revision, 3);
    }

    #[test]
    fn history_keeps_every_revision_for_rollback() {
        let secrets = vec![
            secret_for(sample("ledger", 1, "superseded")),
            secret_for(sample("ledger", 2, "superseded")),
            secret_for(sample("ledger", 3, "deployed")),
        ];
        let all = history(&secrets);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].revision, 3);
        assert_eq!(all[2].revision, 1);
        assert_eq!(releases(&secrets).len(), 1, "list still collapses");
    }

    #[test]
    fn a_corrupt_payload_is_skipped_not_fatal() {
        let secret = Resource::parse(
            "Secret",
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"name": "sh.helm.release.v1.broken.v1", "namespace": "default"},
                "type": "helm.sh/release.v1",
                "data": {"release": "bm90IGd6aXA="},
            }),
        )
        .unwrap();
        assert!(release_from_secret(&secret).is_none());
    }
}
