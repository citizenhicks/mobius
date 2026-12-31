use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use super::ExtensionPackage;
use super::ExtensionPackageKind;
use super::MAX_PLUGIN_ID_BYTES;
use super::MAX_SKILL_BYTES;
use super::RemoteMcpServer;
use super::SKILL_FILE;
use super::Skill;
use super::confined_path;
use super::discover_roots;
use super::hooks;
use super::read_bounded_file;
use super::skill_metadata;
use super::valid_package_name;
use crate::Error;
use crate::Result;

const MAX_PLUGIN_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_PLUGIN_VERSION_BYTES: usize = 128;
const MAX_MCP_SERVERS: usize = 16;
const MAX_MCP_URL_BYTES: usize = 2_048;
const OPENAI_PLUGIN_MANIFEST: &str = ".codex-plugin/plugin.json";
const AGENT_PLUGIN_MANIFEST: &str = "plugin.json";
const MCP_COMPONENTS: [&str; 2] = [".mcp.json", "mcp.json"];
const AGENT_PLUGIN_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";

pub(super) struct LoadedPackage {
    pub(super) root: PathBuf,
    pub(super) metadata: ExtensionPackage,
    pub(super) skills: BTreeMap<String, Skill>,
    pub(super) hooks: Option<hooks::HookDefinitions>,
}

pub(super) fn load(root: PathBuf) -> Result<LoadedPackage> {
    let mut skills = BTreeMap::new();
    let (name, version, description, hooks, mcp_servers) = match load_agent_plugin_manifest(&root)?
    {
        Some(manifest) => {
            let mcp_servers = load_mcp_servers(&root, &manifest.name, None)?;
            discover_agent_plugin_skills(&root, &manifest.name, &mut skills)?;
            (
                manifest.name,
                manifest.version,
                manifest.description,
                None,
                mcp_servers,
            )
        }
        None if root.join(OPENAI_PLUGIN_MANIFEST).exists() => {
            let manifest = load_openai_plugin_manifest(&root)?;
            let mcp_servers =
                load_mcp_servers(&root, &manifest.name, manifest.mcp_servers.as_ref())?;
            discover_openai_plugin_skills(&root, &manifest, &mut skills)?;
            let hooks = hooks::HookDefinitions::load(&root, manifest.hooks.as_ref())?;
            (
                manifest.name,
                manifest.version,
                manifest.description,
                Some(hooks),
                mcp_servers,
            )
        }
        None => return load_skill(root),
    };
    let inspected_hooks = hooks
        .as_ref()
        .map_or_else(Vec::new, hooks::HookDefinitions::inspect);
    if skills.is_empty() && inspected_hooks.is_empty() && mcp_servers.is_empty() {
        return Err(Error::Invalid(format!(
            "plugin `{name}` has no supported contributions"
        )));
    }
    Ok(LoadedPackage {
        root,
        metadata: ExtensionPackage {
            kind: ExtensionPackageKind::Plugin,
            name,
            version,
            description: description.unwrap_or_default(),
            skills: skills.keys().cloned().collect(), // rules-allow: the package metadata and the skill map each own the names
            hooks: inspected_hooks,
            mcp_servers,
        },
        skills,
        hooks,
    })
}

fn load_skill(root: PathBuf) -> Result<LoadedPackage> {
    let path = root.join(SKILL_FILE);
    let content = String::from_utf8(read_bounded_file(&path, MAX_SKILL_BYTES, "skill manifest")?)
        .map_err(|error| {
        Error::Invalid(format!("skill manifest is not valid UTF-8: {error}"))
    })?;
    let (name, description) = skill_metadata(&path, &content);
    if !crate::identifier::valid_kebab_name(&name, MAX_PLUGIN_ID_BYTES) {
        return Err(Error::Invalid(format!(
            "skill name `{name}` must be kebab-case"
        )));
    }
    let skills = BTreeMap::from([(
        name.clone(), // rules-allow: the package metadata and the skill map each own the names
        Skill {
            description: description.clone(), // rules-allow: the package metadata and the skill map each own the names
            location: path,
        },
    )]);
    Ok(LoadedPackage {
        root,
        metadata: ExtensionPackage {
            kind: ExtensionPackageKind::Skill,
            skills: vec![name.clone()], // rules-allow: the package metadata and the skill map each own the names
            name,
            version: None,
            description,
            hooks: Vec::new(),
            mcp_servers: Vec::new(),
        },
        skills,
        hooks: None,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenAiPluginManifest {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    skills: Option<String>,
    #[serde(default)]
    hooks: Option<Value>,
    #[serde(default)]
    mcp_servers: Option<Value>,
    #[serde(default)]
    apps: Option<Value>,
    #[serde(flatten)]
    metadata: BTreeMap<String, Value>,
}

impl OpenAiPluginManifest {
    fn validate(&self) -> Result<()> {
        const METADATA: [&str; 8] = [
            "author",
            "homepage",
            "repository",
            "license",
            "keywords",
            "interface",
            "bundledContentVariant",
            "$schema",
        ];
        if !crate::identifier::valid_kebab_name(&self.name, MAX_PLUGIN_ID_BYTES) {
            return Err(Error::Invalid(format!(
                "plugin name `{}` must be kebab-case",
                self.name
            )));
        }
        if self.version.as_ref().is_some_and(|version| {
            version.is_empty()
                || version.len() > MAX_PLUGIN_VERSION_BYTES
                || !version.bytes().all(|byte| byte.is_ascii_graphic())
        }) {
            return Err(Error::Invalid(format!(
                "plugin `{}` has an invalid version",
                self.name
            )));
        }
        if self
            .description
            .as_ref()
            .is_some_and(|description| description.is_empty() || description.len() > 4_096)
        {
            return Err(Error::Invalid(format!(
                "plugin `{}` has an invalid description",
                self.name
            )));
        }
        if let Some(field) = self
            .metadata
            .keys()
            .find(|field| !METADATA.contains(&field.as_str()))
        {
            return Err(Error::Invalid(format!(
                "plugin `{}` has unknown manifest field `{field}`",
                self.name
            )));
        }
        Ok(())
    }
}

fn load_openai_plugin_manifest(root: &Path) -> Result<OpenAiPluginManifest> {
    let manifest_path = confined_path(root, OPENAI_PLUGIN_MANIFEST, false)?;
    let manifest: OpenAiPluginManifest = serde_json::from_slice(&read_bounded_file(
        &manifest_path,
        MAX_PLUGIN_MANIFEST_BYTES,
        "plugin manifest",
    )?)?;
    manifest.validate()?;
    if manifest.apps.is_some() {
        return Err(Error::Invalid(format!(
            "legacy plugin `{}` declares an unsupported remote contribution",
            manifest.name
        )));
    }
    Ok(manifest)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentPluginManifest {
    #[serde(rename = "$schema")]
    schema: String,
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    author: Option<AgentPluginAuthor>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    keywords: Option<Vec<String>>,
    #[serde(default)]
    extensions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentPluginAuthor {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

fn load_agent_plugin_manifest(root: &Path) -> Result<Option<AgentPluginManifest>> {
    fn unsupported(schema: &str) -> Error {
        Error::Invalid(format!("unsupported Agent Plugin schema `{schema}`"))
    }
    match root.join(AGENT_PLUGIN_MANIFEST).symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(unsupported("")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let path = confined_path(root, AGENT_PLUGIN_MANIFEST, false)?;
    let bytes = read_bounded_file(&path, MAX_PLUGIN_MANIFEST_BYTES, "Agent Plugin manifest")?;
    let manifest: AgentPluginManifest = serde_json::from_slice(&bytes).map_err(|error| {
        // Preserve schema diagnostics even when the rest of an unfamiliar manifest cannot be decoded.
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
        match value
            .get("$schema")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            AGENT_PLUGIN_SCHEMA => Error::from(error),
            schema => unsupported(schema),
        }
    })?;
    if manifest.schema != AGENT_PLUGIN_SCHEMA {
        return Err(unsupported(&manifest.schema));
    }
    if manifest.name.len() > 64
        || !valid_package_name(&manifest.name)
        || manifest
            .version
            .as_ref()
            .is_some_and(|value| value.len() > MAX_PLUGIN_VERSION_BYTES)
        || manifest
            .description
            .as_ref()
            .is_some_and(|value| value.len() > 4_096)
        || manifest.extensions.values().any(|value| !value.is_object())
        || manifest
            .author
            .as_ref()
            .is_some_and(AgentPluginAuthor::is_too_large)
        || manifest
            .homepage
            .as_ref()
            .into_iter()
            .chain(manifest.repository.as_ref())
            .chain(manifest.license.as_ref())
            .any(|value| value.len() > 4_096)
        || manifest
            .keywords
            .as_ref()
            .is_some_and(|values| values.len() > 64 || values.iter().any(|value| value.len() > 256))
    {
        return Err(Error::Invalid(format!(
            "plugin `{}` has an invalid Agent Plugins v1 manifest",
            manifest.name
        )));
    }
    Ok(Some(manifest))
}

impl AgentPluginAuthor {
    fn is_too_large(&self) -> bool {
        self.name
            .as_ref()
            .into_iter()
            .chain(self.email.as_ref())
            .chain(self.url.as_ref())
            .any(|value| value.len() > 4_096)
    }
}

fn load_mcp_servers(
    root: &Path,
    plugin_name: &str,
    inline: Option<&Value>,
) -> Result<Vec<RemoteMcpServer>> {
    let mut servers = BTreeMap::new();
    for component in MCP_COMPONENTS {
        match root.join(component).symlink_metadata() {
            Ok(_) => {
                let path = confined_path(root, component, false)?;
                let value: Value = serde_json::from_slice(&read_bounded_file(
                    &path,
                    MAX_PLUGIN_MANIFEST_BYTES,
                    "MCP configuration",
                )?)?;
                parse_mcp_value(&value, plugin_name, &mut servers)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(inline) = inline {
        match inline {
            Value::String(path) => {
                let path = confined_path(root, path, true)?;
                let value: Value = serde_json::from_slice(&read_bounded_file(
                    &path,
                    MAX_PLUGIN_MANIFEST_BYTES,
                    "MCP configuration",
                )?)?;
                parse_mcp_value(&value, plugin_name, &mut servers)?;
            }
            Value::Object(_) => parse_mcp_value(inline, plugin_name, &mut servers)?,
            _ => {
                return Err(Error::Invalid(format!(
                    "plugin `{plugin_name}` has an invalid `mcpServers` field"
                )));
            }
        }
    }
    Ok(servers
        .into_iter()
        .map(|(name, url)| RemoteMcpServer { name, url })
        .collect())
}

fn parse_mcp_value(
    value: &Value,
    plugin_name: &str,
    servers: &mut BTreeMap<String, String>,
) -> Result<()> {
    let map = value
        .get("mcpServers")
        .unwrap_or(value)
        .as_object()
        .ok_or_else(|| {
            Error::Invalid(format!(
                "plugin `{plugin_name}` MCP configuration must be a JSON object"
            ))
        })?;
    for (name, entry) in map {
        if !valid_package_name(name) {
            return Err(Error::Invalid(format!(
                "plugin `{plugin_name}` has invalid MCP server name `{name}`"
            )));
        }
        let object = entry.as_object().ok_or_else(|| {
            Error::Invalid(format!(
                "plugin `{plugin_name}` MCP server `{name}` must be an object"
            ))
        })?;
        if object.contains_key("command") || object.contains_key("args") {
            return Err(Error::Invalid(format!(
                "plugin `{plugin_name}` MCP server `{name}` uses unsupported local stdio command"
            )));
        }
        if let Some(transport) = object.get("type").and_then(Value::as_str)
            && !matches!(transport, "http" | "streamable-http" | "streamable_http")
        {
            return Err(Error::Invalid(format!(
                "plugin `{plugin_name}` MCP server `{name}` uses unsupported transport `{transport}`"
            )));
        }
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty() && url.len() <= MAX_MCP_URL_BYTES)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "plugin `{plugin_name}` MCP server `{name}` must declare a bounded `url`"
                ))
            })?;
        let parsed = reqwest::Url::parse(url).map_err(|error| {
            Error::Invalid(format!(
                "plugin `{plugin_name}` MCP server `{name}` URL is invalid: {error}"
            ))
        })?;
        if !crate::protocol::tls::external::is_clean_https_url(&parsed) {
            return Err(Error::Invalid(format!(
                "plugin `{plugin_name}` MCP server `{name}` requires a clean HTTPS URL"
            )));
        }
        if servers.contains_key(name) {
            return Err(Error::Duplicate(format!("MCP server `{name}`")));
        }
        if servers.len() == MAX_MCP_SERVERS {
            return Err(Error::Invalid(format!(
                "plugin `{plugin_name}` declares more than {MAX_MCP_SERVERS} MCP servers"
            )));
        }
        servers.insert(name.to_owned(), parsed.to_string());
    }
    Ok(())
}

fn discover_openai_plugin_skills(
    root: &Path,
    manifest: &OpenAiPluginManifest,
    skills: &mut BTreeMap<String, Skill>,
) -> Result<()> {
    let Some(path) = manifest.skills.as_deref() else {
        return Ok(());
    };
    let root = confined_path(root, path, true)?;
    if !root.is_dir() {
        return Err(Error::Invalid(format!(
            "plugin `{}` skills path is not a directory",
            manifest.name
        )));
    }
    discover_roots([root], skills, Some(&manifest.name), false)
}

fn discover_agent_plugin_skills(
    root: &Path,
    plugin_name: &str,
    skills: &mut BTreeMap<String, Skill>,
) -> Result<()> {
    let root = root.join("skills");
    match root.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_dir() => {
            discover_roots([root], skills, Some(plugin_name), false)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn canonical_root(path: &Path) -> Result<PathBuf> {
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(Error::Invalid(format!(
            "plugin root cannot be a symlink: {}",
            path.display()
        )));
    }
    super::canonical_directory(path, "plugin root")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::extensions::inspect_package;

    #[test]
    fn unsupported_agent_manifest_never_falls_back_to_openai_manifest() {
        let temporary = tempfile::tempdir().expect("temporary extensions");
        let plugin = temporary.path().join("remote");
        std::fs::create_dir_all(plugin.join(".codex-plugin")).expect("plugin manifest directory");
        std::fs::write(
            plugin.join(".codex-plugin/plugin.json"),
            r#"{"name":"openai","skills":"./skills"}"#,
        )
        .expect("OpenAI plugin manifest");
        std::fs::write(
            plugin.join("plugin.json"),
            r#"{"$schema":"https://example.com/unsupported.json","name":"remote"}"#,
        )
        .expect("unsupported Agent Plugin manifest");
        write_skill(&plugin, "skills/portable", "portable", "Portable skill");

        let error = inspect_package(plugin).expect_err("unsupported schema must fail closed");

        assert!(
            error
                .to_string()
                .contains("unsupported Agent Plugin schema")
        );
    }

    #[test]
    fn package_inspection_rejects_symlinked_manifest_directory() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().expect("temporary plugin");
        let plugin = temporary.path().join("plugin");
        let outside = temporary.path().join("outside");
        std::fs::create_dir(&plugin).expect("plugin directory");
        std::fs::create_dir(&outside).expect("outside directory");
        std::fs::write(
            outside.join("plugin.json"),
            r#"{"name":"escaped","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .expect("outside manifest");
        symlink(&outside, plugin.join(".codex-plugin")).expect("manifest symlink");

        let error = inspect_package(&plugin).expect_err("manifest symlink must be rejected");

        assert!(error.to_string().contains("contains a symlink"));
    }

    #[test]
    fn mcp_json_accepts_remote_https_and_rejects_local_stdio() {
        let temporary = tempfile::tempdir().expect("temporary plugin");
        let remote = temporary.path().join("remote-mcp");
        std::fs::create_dir(&remote).expect("remote plugin");
        std::fs::write(
            remote.join("plugin.json"),
            r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"remote-mcp"}"#,
        )
        .expect("manifest");
        std::fs::write(
            remote.join(".mcp.json"),
            r#"{"mcpServers":{"docs":{"type":"http","url":"https://mcp.example.com/mcp"}}}"#,
        )
        .expect("remote mcp");

        let inspected = inspect_package(&remote).expect("remote HTTPS MCP should pass");
        assert_eq!(inspected.mcp_servers.len(), 1);
        assert_eq!(inspected.mcp_servers[0].url, "https://mcp.example.com/mcp");

        let local = temporary.path().join("stdio-mcp");
        std::fs::create_dir(&local).expect("local plugin");
        std::fs::write(
            local.join("plugin.json"),
            r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"stdio-mcp"}"#,
        )
        .expect("manifest");
        std::fs::write(
            local.join(".mcp.json"),
            r#"{"mcpServers":{"bad":{"command":"npx","args":["-y","server"]}}}"#,
        )
        .expect("stdio mcp");

        let error = inspect_package(&local).expect_err("local stdio MCP must be rejected");
        assert!(error.to_string().contains("unsupported local stdio"));
    }

    fn write_skill(root: &Path, directory: &str, name: &str, description: &str) {
        let path = root.join(directory);
        std::fs::create_dir_all(&path).expect("create skill directory");
        std::fs::write(
            path.join(SKILL_FILE),
            format!("---\nname: {name}\ndescription: {description}\n---\n"),
        )
        .expect("write skill");
    }
}
