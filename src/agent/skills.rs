//! Bundled MCP skills exposed over the `io.modelcontextprotocol/skills`
//! extension (SEP-2640).
//!
//! All skill documents are embedded at compile time (`include_str!`), so
//! `resources/read`, `skills/list` and `skills/get` never touch the filesystem
//! or the GUI app socket, and path-traversal attacks are structurally
//! impossible.

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// MCP extension identifier for Skills over MCP (SEP-2640).
pub(crate) const EXTENSION_ID: &str = "io.modelcontextprotocol/skills";

/// One static file belonging to a bundled skill.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SkillFile {
    pub(crate) uri: &'static str,
    pub(crate) name: &'static str,
    pub(crate) mime_type: &'static str,
    pub(crate) content: &'static str,
}

/// One bundled skill definition.
#[derive(Clone, Copy, Debug)]
struct SkillDef {
    uri: &'static str,
    files: &'static [SkillFile],
}

const EXPLORE_FILES: &[SkillFile] = &[
    SkillFile {
        uri: "skill://dbdelve-explore/SKILL.md",
        name: "dbdelve-explore/SKILL.md",
        mime_type: "text/markdown",
        content: include_str!("skills/dbdelve-explore/SKILL.md"),
    },
    SkillFile {
        uri: "skill://dbdelve-explore/references/engines.md",
        name: "dbdelve-explore/references/engines.md",
        mime_type: "text/markdown",
        content: include_str!("skills/dbdelve-explore/references/engines.md"),
    },
];

const QUERY_AND_WRITE_FILES: &[SkillFile] = &[
    SkillFile {
        uri: "skill://dbdelve-query-and-write/SKILL.md",
        name: "dbdelve-query-and-write/SKILL.md",
        mime_type: "text/markdown",
        content: include_str!("skills/dbdelve-query-and-write/SKILL.md"),
    },
    SkillFile {
        uri: "skill://dbdelve-query-and-write/references/gate.md",
        name: "dbdelve-query-and-write/references/gate.md",
        mime_type: "text/markdown",
        content: include_str!("skills/dbdelve-query-and-write/references/gate.md"),
    },
];

const WORKSPACE_FILES: &[SkillFile] = &[SkillFile {
    uri: "skill://dbdelve-workspace/SKILL.md",
    name: "dbdelve-workspace/SKILL.md",
    mime_type: "text/markdown",
    content: include_str!("skills/dbdelve-workspace/SKILL.md"),
}];

const SKILLS: &[SkillDef] = &[
    SkillDef {
        uri: "skill://dbdelve-explore/SKILL.md",
        files: EXPLORE_FILES,
    },
    SkillDef {
        uri: "skill://dbdelve-query-and-write/SKILL.md",
        files: QUERY_AND_WRITE_FILES,
    },
    SkillDef {
        uri: "skill://dbdelve-workspace/SKILL.md",
        files: WORKSPACE_FILES,
    },
];

/// One file entry in a skill's manifest (`SkillResource` in SEP-2640).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SkillResource {
    pub(crate) uri: String,
    pub(crate) digest: String,
    pub(crate) size: usize,
}

/// One skill entry returned by `skills/list` and `skills/get` (`Skill` in SEP-2640).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Skill {
    pub(crate) uri: String,
    pub(crate) frontmatter: Map<String, Value>,
    pub(crate) resources: Vec<SkillResource>,
}

/// Response payload for `skills/list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ListSkillsResult {
    pub(crate) skills: Vec<Skill>,
}

/// Response payload for `skills/get`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GetSkillResult {
    pub(crate) skill: Skill,
}

/// Request params for `skills/get`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetSkillParams {
    pub(crate) uri: String,
}

/// Catalog of all bundled DBDelve skills (`skills/list`).
pub(crate) fn list() -> ListSkillsResult {
    ListSkillsResult {
        skills: SKILLS.iter().map(build_skill).collect(),
    }
}

/// Metadata and file manifest for one skill by its `SKILL.md` URI (`skills/get`).
pub(crate) fn get(uri: &str) -> Option<GetSkillResult> {
    SKILLS
        .iter()
        .find(|skill| skill.uri == uri)
        .map(|skill| GetSkillResult {
            skill: build_skill(skill),
        })
}

/// Exact lookup of a bundled skill resource by URI (`resources/read`).
/// Only URIs in the static manifest match, so traversal or unknown paths are
/// refused.
pub(crate) fn read(uri: &str) -> Option<&'static SkillFile> {
    all_files().find(|file| file.uri == uri)
}

/// Every bundled skill file, for `resources/list`.
pub(crate) fn all_files() -> impl Iterator<Item = &'static SkillFile> {
    SKILLS.iter().flat_map(|skill| skill.files.iter())
}

fn build_skill(def: &SkillDef) -> Skill {
    let root = def
        .files
        .iter()
        .find(|file| file.uri == def.uri)
        .expect("bundled skill must include its SKILL.md");
    let frontmatter =
        parse_frontmatter(root.content).expect("bundled SKILL.md must carry valid frontmatter");
    let resources = def
        .files
        .iter()
        .map(|file| SkillResource {
            uri: file.uri.to_string(),
            digest: sha256_digest(file.content.as_bytes()),
            size: file.content.len(),
        })
        .collect();
    Skill {
        uri: def.uri.to_string(),
        frontmatter,
        resources,
    }
}

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(digest(&SHA256, bytes).as_ref()))
}

/// Parse simple `key: value` YAML frontmatter delimited by `---` lines.
/// Values are kept verbatim as strings so the JSON matches `SKILL.md`.
fn parse_frontmatter(markdown: &str) -> Option<Map<String, Value>> {
    let mut lines = markdown.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut map = Map::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let (key, value) = line.split_once(':')?;
        let key = key.trim();
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            })
            .unwrap_or(value);
        map.insert(key.to_string(), Value::String(unquoted.to_string()));
    }
    closed.then_some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_skill_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('-')
            && !name.ends_with('-')
            && !name.contains("--")
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    }

    #[test]
    fn bundled_skills_conform_to_sep_2640_manifest_and_frontmatter_rules() {
        let listed = list();
        assert_eq!(listed.skills.len(), 3);

        for skill in &listed.skills {
            let name = skill
                .frontmatter
                .get("name")
                .and_then(Value::as_str)
                .expect("frontmatter.name must be a string");
            let description = skill
                .frontmatter
                .get("description")
                .and_then(Value::as_str)
                .expect("frontmatter.description must be a string");

            assert!(valid_skill_name(name), "invalid skill name: {name}");
            assert!(
                !description.is_empty() && description.len() <= 1024,
                "invalid description length for {name}: {}",
                description.len()
            );
            assert_eq!(
                skill.uri,
                format!("skill://{name}/SKILL.md"),
                "skill URI must match frontmatter name"
            );

            // `skills/get` agrees verbatim with `skills/list`.
            let fetched = get(&skill.uri).expect("skills/get must find listed skill");
            assert_eq!(&fetched.skill, skill);

            // Every manifest resource is readable and its size + sha256 match raw bytes.
            assert!(
                skill.resources.iter().any(|r| r.uri == skill.uri),
                "manifest must include root SKILL.md"
            );
            for resource in &skill.resources {
                let file = read(&resource.uri).expect("manifest resource must be readable");
                assert_eq!(resource.size, file.content.len());
                assert_eq!(resource.digest, sha256_digest(file.content.as_bytes()));
                assert!(resource.digest.starts_with("sha256:"));
                assert_eq!(resource.digest.len(), "sha256:".len() + 64);
                assert!(
                    resource.uri.starts_with(&format!("skill://{name}/")),
                    "resource URI must be confined to skill://{name}/: {}",
                    resource.uri
                );
            }
        }
    }

    #[test]
    fn read_and_get_reject_unknown_and_traversal_uris() {
        for bad in [
            "",
            "skill://unknown/SKILL.md",
            "skill://dbdelve-explore/../dbdelve-query-and-write/SKILL.md",
            "skill://dbdelve-explore/%2e%2e/SKILL.md",
            "file:///etc/passwd",
        ] {
            assert!(read(bad).is_none(), "read should reject {bad}");
            assert!(get(bad).is_none(), "get should reject {bad}");
        }
    }
}
