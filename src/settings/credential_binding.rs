//! Fail closed when a different harness instance changes credential bindings.
//! Only the six destination/key fields participate in the compare; unrelated
//! edits survive the transaction. Never hold the config lock across probes.
use super::{api_endpoint, get, saved_binding_values};
use crate::config::{Config, DEFAULT_ENDPOINT, ModelConfig};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use toml::Value;

const KEYS: [&str; 6] = [
    "model.endpoint",
    "model.api_key",
    "vision.endpoint",
    "vision.api_key",
    "omni.endpoint",
    "omni.api_key",
];
const CREDENTIALS: [usize; 3] = [1, 3, 5];

pub(crate) fn is_binding(key: &str) -> bool {
    KEYS.contains(&key)
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Fields([Option<String>; 6]);
impl Fields {
    fn saved(raw: &Value, project: bool) -> Result<Self> {
        let mut fields = Self::default();
        for (i, key) in KEYS.iter().enumerate() {
            // Project trust never authorizes Omni settings.
            if project && i >= 4 {
                continue;
            }
            if let Some(value) = get(raw, key) {
                fields.0[i] = Some(value.as_str().context(
                    "Cannot verify credential destination; check the endpoint and key types."
                )?.to_owned());
            }
        }
        Ok(fields)
    }
    fn read(path: Option<&Path>, project: bool) -> Result<Self> {
        match path.map(saved_binding_values).transpose()?.flatten() {
            Some(raw) => Self::saved(&raw, project),
            None => Ok(Self::default()),
        }
    }
    fn env() -> Self {
        let mut fields = Self::default();
        fields.0[0] = crate::paths::env_var("ENDPOINT")
            .ok()
            .filter(|v| !v.trim().is_empty());
        fields.0[1] = crate::paths::env_var("API_KEY").ok();
        fields
    }
    fn from_config(config: &Config) -> Self {
        Self([
            Some(config.model.endpoint.clone()),
            Some(config.model.api_key.clone()),
            Some(config.vision.endpoint.clone()),
            Some(config.vision.api_key.clone()),
            Some(config.omni.endpoint.clone()),
            Some(config.omni.api_key.clone()),
        ])
    }
    fn overlay(&self, upper: &Self) -> Self {
        Self(std::array::from_fn(|i| {
            upper.0[i].clone().or_else(|| self.0[i].clone())
        }))
    }
    fn value(&self, i: usize) -> &str {
        self.0[i]
            .as_deref()
            .unwrap_or(if i == 0 { DEFAULT_ENDPOINT } else { "" })
    }
    fn destination(&self, key: usize) -> String {
        let endpoint = self.value(key - 1);
        // Vision inherits the model endpoint when unset; Omni requires an
        // explicit endpoint for its own key (validated in the runtime too).
        let endpoint = if key == 3 && endpoint.trim().is_empty() {
            self.value(0)
        } else {
            endpoint
        };
        if key == 5 {
            endpoint.trim().to_owned()
        } else {
            api_endpoint(endpoint)
        }
    }
}

/// No Debug/serialization of the secret snapshot. Kept only for the lifetime
/// of a prepared edit. A change to an unrelated setting does not invalidate it.
#[derive(Clone)]
pub(crate) struct Snapshot {
    global_path: PathBuf,
    project_path: Option<PathBuf>,
    global: Fields,
    project: Fields,
    env: Fields,
}
impl Snapshot {
    pub(crate) fn capture(global: &Path, project: Option<&Path>) -> Result<Self> {
        Ok(Self {
            global_path: global.to_owned(),
            project_path: project.map(Path::to_owned),
            global: Fields::read(Some(global), false)?,
            project: Fields::read(project, true)?,
            env: Fields::env(),
        })
    }
    fn check_layers(&self, global: &Fields) -> Result<()> {
        ensure!(
            *global == self.global
                && Fields::read(self.project_path.as_deref(), true)? == self.project
                && Fields::env() == self.env,
            "Credential destination changed in another config transaction. Nothing was saved or applied; reopen the connection and retry."
        );
        Ok(())
    }
    pub(crate) fn check_current(&self) -> Result<()> {
        self.check_layers(&Fields::read(Some(&self.global_path), false)?)
    }
    fn check_locked(&self, raw: &Value) -> Result<()> {
        self.check_layers(&Fields::saved(raw, false)?)
    }
    fn validate(&self, after: &Fields, effective: &Config, replaced: [bool; 3]) -> Result<()> {
        let live = Fields::from_config(effective);
        // The global key can survive removal of an environment or trusted
        // project override. Validate all launch layers, not merely the one
        // hiding a conflicting destination right now.
        for upper in [
            Fields::default(),
            self.project.clone(),
            self.env.clone(),
            self.project.overlay(&self.env),
        ] {
            let old = self.global.overlay(&upper);
            let next = after.overlay(&upper);
            for (slot, key) in CREDENTIALS.into_iter().enumerate() {
                let replaced_here = replaced[slot] && upper.0[key].is_none();
                if !replaced_here
                    && !old.value(key).is_empty()
                    && old.destination(key) != next.destination(key)
                {
                    bail!(
                        "Clear {} before changing its saved credential destination, or align the launch override.",
                        KEYS[key]
                    );
                }
                if replaced_here && !next.value(key).is_empty() {
                    ensure!(
                        next.destination(key) == live.destination(key),
                        "{} belongs to a different saved destination than this session. Nothing was saved or applied; align the endpoint or reopen the connection and retry.",
                        KEYS[key]
                    );
                }
            }
        }
        Ok(())
    }
    pub(crate) fn validate_scalar(
        &self,
        key: &str,
        value: Option<&Value>,
        effective: &Config,
    ) -> Result<()> {
        let i = KEYS
            .iter()
            .position(|k| *k == key)
            .context("Not a credential binding")?;
        let mut after = self.global.clone();
        after.0[i] = value
            .map(|v| {
                v.as_str()
                    .context("Credential field must be text")
                    .map(str::to_owned)
            })
            .transpose()?;
        let mut replaced = [false; 3];
        if i % 2 == 1 {
            // Reset is an explicit removal, not permission to erase a
            // different recipient's newly saved credential. A same-origin
            // clear remains valid, and the guided connection's explicit
            // endpoint-and-key transaction can intentionally replace a pair.
            if after.value(i).is_empty() && !self.global.value(i).is_empty() {
                let live = Fields::from_config(effective);
                ensure!(
                    self.global.destination(i) == live.destination(i),
                    "{} belongs to a different saved destination than this session. Nothing was cleared; reopen the connection and retry.",
                    KEYS[i]
                );
            }
            replaced[i / 2] = true;
        }
        self.validate(&after, effective, replaced)
    }
    pub(crate) fn validate_connection(&self, effective: &Config, write_key: bool) -> Result<()> {
        let mut after = self.global.clone();
        after.0[0] = Some(effective.model.endpoint.trim().to_owned());
        if write_key {
            after.0[1] = Some(effective.model.api_key.clone());
        }
        self.validate(&after, effective, [write_key, false, false])
    }
    pub(crate) fn save_key(&self, key: &str, value: Option<Value>, private: bool) -> Result<()> {
        Config::save_key_checked(&self.global_path, key, value, private, |raw| {
            self.check_locked(raw)
        })
    }
    pub(crate) fn save_connection(&self, connection: &ModelConfig, write_key: bool) -> Result<()> {
        connection
            .save_connection_checked(&self.global_path, write_key, |raw| self.check_locked(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(raw: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, raw).unwrap();
        (dir, path)
    }
    fn no_env(mut snapshot: Snapshot) -> Snapshot {
        // Non-mutating test isolation: compare only via validate, never
        // modify the process environment or require a real key.
        snapshot.env = Fields::default();
        snapshot
    }
    #[test]
    fn stale_new_keys_are_rejected_for_all_three_destinations() {
        for (key, endpoint, section) in [
            ("model.api_key", "model", "model"),
            ("vision.api_key", "vision", "vision"),
            ("omni.api_key", "omni", "omni"),
        ] {
            let (_d, path) = file(&format!(
                "[{section}]\nendpoint='http://127.0.0.1:9001/v1'\n"
            ));
            let snap = no_env(Snapshot::capture(&path, None).unwrap());
            let mut effective = Config::builtin();
            let a = "http://127.0.0.1:9000/v1".to_owned();
            match endpoint {
                "model" => effective.model.endpoint = a,
                "vision" => effective.vision.endpoint = a,
                _ => effective.omni.endpoint = a,
            }
            let keyval = Value::String("fixture-only".into());
            assert!(
                snap.validate_scalar(key, Some(&keyval), &effective)
                    .is_err()
            );
        }
    }
    #[test]
    fn stale_reset_cannot_remove_another_destination_key_but_same_origin_can() {
        for (key, section) in [
            ("model.api_key", "model"),
            ("vision.api_key", "vision"),
            ("omni.api_key", "omni"),
        ] {
            let (_dir, path) = file(&format!(
                "[{section}]\nendpoint='http://127.0.0.1:9001/v1'\napi_key='fixture'\n"
            ));
            let snap = no_env(Snapshot::capture(&path, None).unwrap());
            let mut cfg = Config::builtin();
            let wrong = "http://127.0.0.1:9000/v1".to_owned();
            match section {
                "model" => cfg.model.endpoint = wrong,
                "vision" => cfg.vision.endpoint = wrong,
                _ => cfg.omni.endpoint = wrong,
            }
            assert!(snap.validate_scalar(key, None, &cfg).is_err());
            let same = "http://127.0.0.1:9001/v1".to_owned();
            match section {
                "model" => cfg.model.endpoint = same,
                "vision" => cfg.vision.endpoint = same,
                _ => cfg.omni.endpoint = same,
            }
            assert!(snap.validate_scalar(key, None, &cfg).is_ok());
        }
    }

    #[test]
    fn inherited_vision_and_project_or_environment_launch_layers_are_checked() {
        let (_d, global) =
            file("[model]\nendpoint='http://127.0.0.1:9000'\n[vision]\napi_key='fixture-vision'\n");
        let mut snap = no_env(Snapshot::capture(&global, None).unwrap());
        let mut effective = Config::builtin();
        effective.model.endpoint = "http://127.0.0.1:9001".into();
        let b = Value::String(effective.model.endpoint.clone());
        assert!(
            snap.validate_scalar("model.endpoint", Some(&b), &effective)
                .is_err()
        );
        snap.project.0[0] = Some("http://127.0.0.1:9001".into());
        let key = Value::String("fixture-key".into());
        assert!(
            snap.validate_scalar("model.api_key", Some(&key), &effective)
                .is_err()
        );
        effective.model.endpoint = "http://127.0.0.1:9000/v1/".into();
        snap.project = Fields::default();
        assert!(
            snap.validate_scalar("model.api_key", Some(&key), &effective)
                .is_ok()
        );
        snap.env.0[0] = Some("http://127.0.0.1:9001".into());
        assert!(
            snap.validate_scalar("model.api_key", Some(&key), &effective)
                .is_err()
        );
    }
    #[test]
    fn cas_keeps_unrelated_writes_and_rejects_late_key_or_endpoint_changes() {
        let (_d, global) = file("[model]\nendpoint='http://127.0.0.1:9000'\n");
        let snap = Snapshot::capture(&global, None).unwrap();
        Config::save_key(&global, "ui.bell", Some(false.into()), false).unwrap();
        let next = Value::String("http://127.0.0.1:9001".into());
        snap.save_key("model.endpoint", Some(next.clone()), false)
            .unwrap();
        assert!(
            std::fs::read_to_string(&global)
                .unwrap()
                .contains("bell = false")
        );
        assert!(
            snap.save_key("model.api_key", Some("fixture".into()), true)
                .is_err()
        );
        let snap = Snapshot::capture(&global, None).unwrap();
        Config::save_key(&global, "model.api_key", Some("fixture".into()), true).unwrap();
        let before = std::fs::read(&global).unwrap();
        assert!(snap.save_key("model.endpoint", Some(next), false).is_err());
        assert_eq!(std::fs::read(&global).unwrap(), before);
    }

    #[test]
    fn invalid_concurrent_source_never_echoes_a_credential_line() {
        let (_dir, global) = file("[model]\nendpoint='http://127.0.0.1:9000'\n");
        let snap = Snapshot::capture(&global, None).unwrap();
        let malformed = "[model]\napi_key = 'FIXTURE_PRIVATE_MARKER\n";
        std::fs::write(&global, malformed).unwrap();
        let error = snap
            .save_key(
                "model.endpoint",
                Some("http://127.0.0.1:9001".into()),
                false,
            )
            .unwrap_err();
        assert!(!format!("{error:#}").contains("FIXTURE_PRIVATE_MARKER"));
        assert_eq!(std::fs::read_to_string(&global).unwrap(), malformed);
    }
}
