//! `.archetect/rendered.toml`: what a completed render produced this tree from.
//!
//! Written once a top-level render has completed, never mid-render and never for an archetype a script composes, into
//! the render's destination: the archetype that rendered (a catalog's leaf, with the catalogs it was reached through),
//! its source and revision, the catalog path, the facts its manifests declare, every answer's key, and the values of
//! only those answers a manifest names in `record_answers`. A durable fact in the repository itself, so a later reader (a tool learning what the repository
//! is, an upgrade render) reads it by path, with nothing else running.
//!
//! The file is written whole (a temporary file, synced, renamed over the old one, the directory synced), so a reader
//! sees the previous record or this one, never a torn one. A later render into the same destination replaces it.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use serde::Serialize;

use archetect_api::ContextValue;

use crate::archetype::archetype::Archetype;
use crate::archetype::render_context::RenderContext;
use crate::source::SourceType;

/// The record's directory, relative to the destination.
pub const DIR: &str = ".archetect";
/// The record's file name, in [`DIR`].
pub const FILE: &str = "rendered.toml";
/// The record's schema: a reader that meets a higher one refuses it by name rather than misreading it.
pub const SCHEMA: u32 = 1;

const HEADER: &str =
    "# Written by archetect when a render completed: what produced this tree. Replaced whole by the next\n\
                      # render into this directory; never edited by hand.\n";

/// One archetype a render passed through: a catalog dispatching to a leaf is two, the catalog first.
#[derive(Clone, Debug)]
pub struct Link {
    source: String,
    rev: Option<String>,
    gitref: Option<String>,
    facts: BTreeMap<String, serde_yaml::Value>,
    record_answers: Vec<String>,
}

impl Link {
    /// The link `archetype` makes when it renders.
    pub fn of(archetype: &Archetype) -> Self {
        let (source, rev, gitref) = match archetype.source() {
            Some(source) => match source.source_type() {
                SourceType::RemoteGit {
                    url, tree_dir, gitref, ..
                } => (url.clone(), tree_dir.file_name().map(str::to_owned), gitref.clone()),
                other => (other.source().to_owned(), None, None),
            },
            None => (archetype.root().to_string(), None, None),
        };
        let manifest = archetype.manifest();
        Link {
            source,
            rev,
            gitref,
            facts: manifest.facts().clone(),
            record_answers: manifest.record_answers().to_vec(),
        }
    }
}

#[derive(Debug, Serialize)]
struct Record {
    schema: u32,
    archetect: String,
    archetype: Produced,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    via: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    facts: BTreeMap<String, toml::Value>,
    answers: Answers,
}

#[derive(Debug, Serialize)]
struct Produced {
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gitref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog_path: Option<String>,
}

#[derive(Debug, Serialize)]
struct Answers {
    keys: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    values: BTreeMap<String, toml::Value>,
}

/// The record's path under `destination`.
pub fn path(destination: &Utf8Path) -> Utf8PathBuf {
    destination.join(DIR).join(FILE)
}

/// Write the record for a completed render at `action` into `render_context`'s destination, returning its path. `Err`
/// names what couldn't be recorded or written.
pub fn record(render_context: &RenderContext, action: Option<&str>) -> Result<Utf8PathBuf, String> {
    let text = render(render_context, action)?;
    let path = path(render_context.destination());
    write_whole(&path, &text).map_err(|e| format!("couldn't write {path}: {e}"))?;
    Ok(path)
}

/// The record's text, from what `render_context` recorded: the archetypes it rendered through and its answers.
/// The last archetype is the one that rendered; facts and `record_answers` gather along the chain, the later winning.
pub fn render(render_context: &RenderContext, action: Option<&str>) -> Result<String, String> {
    let chain = render_context.rendered();
    let Some(leaf) = chain.last() else {
        return Err("no archetype rendered, so there is nothing to record".to_owned());
    };
    let mut facts = BTreeMap::new();
    let mut recordable = Vec::new();
    for link in &chain {
        for (key, value) in &link.facts {
            let value = toml::Value::try_from(value).map_err(|e| {
                format!(
                    "fact `{key}` of {} has no TOML form ({e}): a fact is a string, number, bool, list or map",
                    link.source
                )
            })?;
            facts.insert(key.clone(), value);
        }
        recordable.extend(link.record_answers.iter().cloned());
    }

    // The keys the archetype's prompts resolved, however each was answered (asked, supplied, defaulted). An answer
    // supplied but asked by no prompt (a user's configured author_name, say) is the caller's, not this archetype's.
    let answered = render_context.answered();
    let keys: Vec<String> = answered.keys().cloned().collect();
    let mut values = BTreeMap::new();
    for key in &recordable {
        if let Some(value) = answered.get(key).and_then(as_toml) {
            values.insert(key.clone(), value);
        }
    }

    let record = Record {
        schema: SCHEMA,
        archetect: env!("CARGO_PKG_VERSION").to_owned(),
        archetype: Produced {
            source: leaf.source.clone(),
            rev: leaf.rev.clone(),
            gitref: leaf.gitref.clone(),
            catalog_path: action.map(str::to_owned),
        },
        via: chain[..chain.len() - 1]
            .iter()
            .map(|link| link.source.clone())
            .collect(),
        facts,
        answers: Answers { keys, values },
    };
    let body = toml::to_string(&record).map_err(|e| format!("couldn't form {FILE}: {e}"))?;
    Ok(format!("{HEADER}{body}"))
}

/// A recorded answer's TOML form; nil has none, so a nil answer records its key only.
fn as_toml(value: &ContextValue) -> Option<toml::Value> {
    match value {
        ContextValue::Nil => None,
        other => toml::Value::try_from(other).ok(),
    }
}

/// `text` at `path`, whole: a sibling temporary file written and synced, renamed over `path`, its directory synced.
fn write_whole(path: &Utf8Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Utf8Path::new("."));
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{FILE}.{}", std::process::id()));
    let written = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(e) = written.and_then(|()| fs::rename(&temp, path)) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    File::open(dir)?.sync_all()
}
