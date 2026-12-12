//! What the status bar widgets of View › Appearance › Status Bar Widgets show, for widgets whose
//! content is worked out from the session: File System Sync, Aggregator, JSON Schema and Rust
//! Resolve Context. (Grid Position follows the data grid's selection, which the shell owns.)

use std::path::Path;

use codecraft_syntax::Language;
use serde::Serialize;

use crate::Session;

/// File System Sync: whether the project's files are in step with the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "pending")]
pub enum FileSync {
    /// No project, so nothing to keep in sync.
    NoProject,
    /// The project is not being watched: external changes are seen only on Reload All from Disk.
    NotWatching,
    /// External changes are waiting to be applied.
    Syncing(usize),
    InSync,
}

pub fn file_sync(s: &Session) -> FileSync {
    if s.ws.project.is_none() {
        FileSync::NoProject
    } else if !s.is_watching() {
        FileSync::NotWatching
    } else {
        match s.external_changes_pending() {
            0 => FileSync::InSync,
            n => FileSync::Syncing(n),
        }
    }
}

/// Aggregator: everything running in the background (background tasks, runs, debug sessions,
/// agent jobs, database queries, Git operations; language servers run all the time and are not
/// counted), as titles.
pub fn background_work(s: &Session) -> Vec<String> {
    let mut v: Vec<String> = s.ws.tasks.values().map(|t| t.title.clone()).collect();
    v.extend(crate::misc::processes(s).into_iter().filter(|p| p.kind != "languageServer").map(|p| p.title));
    v
}

/// JSON Schema: for a JSON file, the schema its top-level `"$schema"` names, as
/// `(short name, full reference)`; `None` when it names none.
pub fn json_schema(text: &str) -> Option<(String, String)> {
    // The key is conventionally first; look only at the start of the file.
    let head: String = text.chars().take(8192).collect();
    let at = head.find("\"$schema\"")?;
    let rest = head.get(at + "\"$schema\"".len()..)?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let reference = rest.get(..end)?.trim().to_string();
    if reference.is_empty() {
        return None;
    }
    let last = reference.trim_end_matches(['/', '#']).rsplit(['/', '\\']).next().unwrap_or(&reference);
    let short = last.strip_suffix(".json").unwrap_or(last);
    let short = short.strip_suffix(".schema").unwrap_or(short);
    let short = if short.is_empty() { reference.clone() } else { short.to_string() };
    Some((short, reference))
}

/// The JSON Schema widget's text for the active editor: `None` unless it shows a JSON file.
pub fn active_json_schema(s: &Session) -> Option<JsonSchemaWidget> {
    let (_, d) = s.ws.active()?;
    if d.language != Language::Json {
        return None;
    }
    let text = d.doc.slice(0..8192);
    Some(match json_schema(&text) {
        Some((name, reference)) => JsonSchemaWidget { label: format!("JSON: {name}"), detail: reference },
        None => JsonSchemaWidget {
            label: "No JSON schema".into(),
            detail: "The file names no schema: add a top-level \"$schema\" to choose one".into(),
        },
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JsonSchemaWidget {
    pub label: String,
    /// The schema reference, or why there is none (the tooltip).
    pub detail: String,
}

/// Rust Resolve Context: the crate (Cargo package and target) the active Rust file is analysed
/// in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResolveContext {
    pub package: String,
    pub target: String,
    /// `lib`, `bin`, `test`, `example`, `bench`, `build script`.
    pub kind: String,
}

impl ResolveContext {
    pub fn label(&self) -> String {
        if self.target == self.package || self.target.replace('-', "_") == self.package.replace('-', "_") {
            format!("{} ({})", self.package, self.kind)
        } else {
            format!("{} › {} ({})", self.package, self.target, self.kind)
        }
    }
}

pub fn active_resolve_context(s: &Session) -> Option<ResolveContext> {
    let (_, d) = s.ws.active()?;
    if d.language != Language::Rust {
        return None;
    }
    let path = d.path.as_deref()?;
    let meta = s.ws.project.as_ref()?.cargo.as_ref()?;
    // Cargo reports canonical paths (`/private/var/…` for `/var/…` on macOS).
    resolve_context(meta, path).or_else(|| resolve_context(meta, &std::fs::canonicalize(path).ok()?))
}

pub fn resolve_context(meta: &codecraft_cargo::CargoMetadata, path: &Path) -> Option<ResolveContext> {
    let package = meta.package_for_file(path)?;
    let target = crate::run_cmds::target_for_file(&package.targets, path)?;
    let kind = if target.is_lib() {
        "lib"
    } else if target.is_bin() {
        "bin"
    } else if target.is_build_script() {
        "build script"
    } else if target.is_bench() {
        "bench"
    } else {
        target.kind.first().map(String::as_str).unwrap_or("target")
    };
    Some(ResolveContext { package: package.name.clone(), target: target.name.clone(), kind: kind.into() })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use codecraft_cargo::{CargoMetadata, Package, Target};

    use super::*;

    #[test]
    fn json_schema_names_the_top_level_schema() {
        let text = "{\n  \"$schema\" : \"https://json.schemastore.org/package.json\",\n  \"name\": \"x\"\n}";
        assert_eq!(json_schema(text), Some(("package".into(), "https://json.schemastore.org/package.json".into())));
        assert_eq!(json_schema(r#"{"$schema":"./schemas/app.schema.json"}"#).map(|s| s.0), Some("app".into()));
        assert_eq!(
            json_schema(r#"{"$schema":"http://json-schema.org/draft-07/schema#"}"#).map(|s| s.0),
            Some("schema".into())
        );
        assert_eq!(json_schema(r#"{"name": "no schema"}"#), None);
        assert_eq!(json_schema(r#"{"$schema": 3}"#), None);
        assert_eq!(json_schema(r#"{"$schema": ""}"#), None);
        assert_eq!(json_schema(r#"{"$schema": "unterminated"#), None);
        assert_eq!(json_schema("{\"$schema\""), None);
        assert_eq!(json_schema("ünïcödé \"$schema\": \"é/ü.json\""), Some(("ü".into(), "é/ü.json".into())));
    }

    fn target(name: &str, kind: &str, src: &str) -> Target {
        Target { name: name.into(), kind: vec![kind.into()], src_path: PathBuf::from(src), ..Target::default() }
    }

    #[test]
    fn resolve_context_is_the_package_and_target_of_the_file() {
        let pkg = Package {
            id: "shop 0.1.0".into(),
            name: "shop".into(),
            manifest_path: PathBuf::from("/p/Cargo.toml"),
            targets: vec![
                target("shop", "lib", "/p/src/lib.rs"),
                target("shop", "bin", "/p/src/main.rs"),
                target("tool", "bin", "/p/src/bin/tool.rs"),
                target("build-script-build", "custom-build", "/p/build.rs"),
            ],
            ..Package::default()
        };
        let meta =
            CargoMetadata { packages: vec![pkg], workspace_members: vec!["shop 0.1.0".into()], ..Default::default() };
        let label = |p: &str| resolve_context(&meta, Path::new(p)).map(|c| c.label());
        assert_eq!(label("/p/src/util.rs").as_deref(), Some("shop (lib)"));
        assert_eq!(label("/p/src/main.rs").as_deref(), Some("shop (bin)"));
        assert_eq!(label("/p/src/bin/tool.rs").as_deref(), Some("shop › tool (bin)"));
        assert_eq!(label("/p/build.rs").as_deref(), Some("shop › build-script-build (build script)"));
        assert_eq!(label("/elsewhere/x.rs"), None);
    }

    #[test]
    fn file_sync_and_background_work_without_a_project() {
        let s = Session::new();
        assert_eq!(file_sync(&s), FileSync::NoProject);
        assert!(background_work(&s).is_empty());
        assert_eq!(active_json_schema(&s), None);
        assert_eq!(active_resolve_context(&s), None);
    }
}
