//! What an addon offers.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AddonUrl;
use crate::json::{flag, list, strings, text};
use crate::SourceError;

/// The parts of a manifest TurkoStream uses. Texts are already cleaned of the
/// addon's private address, so this can be stored and shown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub logo: Option<String>,
    pub resources: Vec<Resource>,
    pub catalogs: Vec<Catalog>,
    /// Has a settings page.
    pub configurable: bool,
    /// Useless until it is set up on that page.
    pub configuration_required: bool,
    pub adult: bool,
    pub p2p: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Resource {
    pub name: String,
    pub types: Vec<String>,
    /// `None`: every id.
    pub id_prefixes: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Catalog {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub extra: Vec<Extra>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Extra {
    pub name: String,
    pub required: bool,
    pub options: Vec<String>,
}

impl Catalog {
    #[must_use]
    pub fn supports(&self, extra: &str) -> bool {
        self.extra.iter().any(|e| e.name == extra)
    }

    /// Can be listed without asking anything (a home row).
    #[must_use]
    pub fn browsable(&self) -> bool {
        self.extra.iter().all(|e| !e.required)
    }

    /// Can be searched with nothing but the text.
    #[must_use]
    pub fn searchable(&self) -> bool {
        self.supports("search") && self.extra.iter().all(|e| !e.required || e.name == "search")
    }
}

impl Manifest {
    /// # Errors
    /// `BadResponse` when it is not an addon manifest.
    pub fn read(v: &Value, from: &AddonUrl) -> Result<Self, SourceError> {
        let (Some(id), Some(name)) = (text(v, "id"), text(v, "name")) else { return Err(SourceError::BadResponse) };
        if v.get("resources").and_then(Value::as_array).is_none() {
            return Err(SourceError::BadResponse);
        }
        let types = strings(v, "types").unwrap_or_default();
        let prefixes = prefixes(v);
        let resources = list(v, "resources")
            .iter()
            .filter_map(|r| match r {
                // The short form takes the manifest's types and prefixes.
                Value::String(name) => Some(Resource { name: name.clone(), types: types.clone(), id_prefixes: prefixes.clone() }),
                // The long form stands alone: no `idPrefixes` there means
                // every id, whatever the manifest says.
                Value::Object(_) => Some(Resource { name: text(r, "name")?, types: strings(r, "types").unwrap_or_else(|| types.clone()), id_prefixes: self::prefixes(r) }),
                _ => None,
            })
            .collect();
        let hints = v.get("behaviorHints").unwrap_or(&Value::Null);
        Ok(Self {
            id: from.clean(&id),
            name: from.clean(&name),
            version: text(v, "version").map(|t| from.clean(&t)).unwrap_or_default(),
            description: text(v, "description").map(|t| from.clean(&t)).unwrap_or_default(),
            logo: super::meta::image(v, "logo", from).filter(|l| !from.leaks_in(l)),
            resources,
            catalogs: list(v, "catalogs").iter().filter_map(|c| catalog(c, from)).collect(),
            configurable: flag(hints, "configurable"),
            configuration_required: flag(hints, "configurationRequired"),
            adult: flag(hints, "adult"),
            p2p: flag(hints, "p2p"),
        })
    }

    /// Whether to ask this addon at all. Catalogs are listed by the manifest
    /// itself and never filtered by id.
    #[must_use]
    pub fn serves(&self, resource: &str, kind: &str, id: &str) -> bool {
        if resource == "catalog" {
            return self.catalogs.iter().any(|c| c.kind == kind && c.id == id);
        }
        self.resources.iter().any(|r| {
            r.name == resource && r.types.iter().any(|t| t == kind) && r.id_prefixes.as_ref().is_none_or(|p| p.iter().any(|p| id.starts_with(p.as_str())))
        })
    }
}

/// An empty list is what some addons send for "no filter".
fn prefixes(v: &Value) -> Option<Vec<String>> {
    strings(v, "idPrefixes").filter(|p| !p.is_empty())
}

fn catalog(v: &Value, from: &AddonUrl) -> Option<Catalog> {
    let id = text(v, "id")?;
    let mut extra: Vec<Extra> = list(v, "extra")
        .iter()
        .filter_map(|e| Some(Extra { name: text(e, "name")?, required: flag(e, "isRequired"), options: strings(e, "options").unwrap_or_default() }))
        .collect();
    // The older form: two plain lists of names.
    let required = strings(v, "extraRequired").unwrap_or_default();
    for name in strings(v, "extraSupported").unwrap_or_default().iter().chain(&required) {
        if !extra.iter().any(|e| &e.name == name) {
            let options = if name == "genre" { strings(v, "genres").unwrap_or_default() } else { Vec::new() };
            extra.push(Extra { name: name.clone(), required: required.contains(name), options });
        }
    }
    Some(Catalog { kind: text(v, "type")?, name: text(v, "name").map_or_else(|| id.clone(), |n| from.clean(&n)), id, extra })
}
