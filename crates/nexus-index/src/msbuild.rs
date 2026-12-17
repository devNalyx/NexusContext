//! Static MSBuild project-file reading (issue #143).
//!
//! Reads `ProjectReference` and `PackageReference` items from `.csproj`,
//! `.fsproj`, `.vbproj`, `.props` and `.targets` files as *declared* data.
//! Nothing is evaluated: no MSBuild, no restore, no targets, no imports
//! followed, no property expansion, no network. `Condition` text is kept
//! verbatim and flagged; `$(...)`/`@(...)`/`%(...)` expressions and globs are
//! recorded as unresolved instead of guessed. DTDs are rejected by the XML
//! parser, so entity expansion is impossible.

use std::path::{Component, Path, PathBuf};

/// Extensions treated as MSBuild project files.
pub fn is_project_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("csproj" | "fsproj" | "vbproj" | "props" | "targets")
    )
}

/// One declared item, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredItem {
    /// `ProjectReference` or `PackageReference`.
    pub item_type: &'static str,
    /// `include`, `update` or `remove`.
    pub operation: &'static str,
    /// One value of the operation attribute (`;`-separated lists are split).
    pub value: String,
    /// `Version` attribute or child element, verbatim.
    pub version: Option<String>,
    /// Item + enclosing `ItemGroup`/`Choose`/`When` conditions joined with
    /// ` && `, verbatim and unevaluated.
    pub condition: Option<String>,
    /// 1-based line of the item element.
    pub line: u32,
}

/// Parses declared items. Malformed XML (or a DTD) is an `Err` with a short,
/// content-free reason - the caller records it as a diagnostic.
pub fn parse_items(text: &str) -> Result<Vec<DeclaredItem>, String> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(text, options).map_err(|e| match e {
        roxmltree::Error::DtdDetected => "dtd_rejected".to_string(),
        _ => "malformed_xml".to_string(),
    })?;

    let mut items = Vec::new();
    for node in doc.descendants().filter(|n| n.is_element()) {
        let item_type = match node.tag_name().name() {
            "ProjectReference" => "ProjectReference",
            "PackageReference" => "PackageReference",
            _ => continue,
        };
        // Only items inside an ItemGroup are MSBuild items; a same-named
        // element elsewhere (e.g. inside a ProjectExtensions blob) is not.
        if !node
            .ancestors()
            .skip(1)
            .any(|a| a.is_element() && a.tag_name().name() == "ItemGroup")
        {
            continue;
        }
        let (operation, raw) = if let Some(v) = node.attribute("Include") {
            ("include", v)
        } else if let Some(v) = node.attribute("Update") {
            ("update", v)
        } else if let Some(v) = node.attribute("Remove") {
            ("remove", v)
        } else {
            continue;
        };

        let version = node.attribute("Version").map(str::to_string).or_else(|| {
            node.children()
                .find(|c| c.is_element() && c.tag_name().name() == "Version")
                .and_then(|c| c.text())
                .map(|t| t.trim().to_string())
        });

        let mut conditions: Vec<String> = node
            .ancestors()
            .filter(|a| a.is_element())
            .filter_map(|a| a.attribute("Condition"))
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        conditions.reverse(); // outermost first
        let condition = (!conditions.is_empty()).then(|| conditions.join(" && "));
        let line = doc.text_pos_at(node.range().start).row;

        for value in raw.split(';').map(str::trim).filter(|v| !v.is_empty()) {
            items.push(DeclaredItem {
                item_type,
                operation,
                value: value.to_string(),
                version: version.clone(),
                condition: condition.clone(),
                line,
            });
        }
    }
    Ok(items)
}

/// How a `ProjectReference Include` value resolves, statically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectTarget {
    /// Repo-relative, lexically normalized path (forward slashes).
    Path(String),
    /// Contains an MSBuild expression - never expanded.
    UnevaluatedExpression,
    /// Contains a glob wildcard - never expanded.
    Wildcard,
    /// Normalizes outside the indexed root (or is absolute).
    OutOfRoot,
}

/// Resolves a reference relative to the declaring project's directory using
/// purely lexical normalization: no filesystem access, no symlink following.
pub fn resolve_project_target(project_rel_path: &str, value: &str) -> ProjectTarget {
    if value.contains("$(") || value.contains("@(") || value.contains("%(") {
        return ProjectTarget::UnevaluatedExpression;
    }
    if value.contains('*') || value.contains('?') {
        return ProjectTarget::Wildcard;
    }
    let value = value.replace('\\', "/");
    let candidate = Path::new(&value);
    if candidate.is_absolute() || value.starts_with('/') || value.chars().nth(1) == Some(':') {
        return ProjectTarget::OutOfRoot;
    }
    let base = Path::new(project_rel_path)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let mut out = PathBuf::new();
    for component in base.join(candidate).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return ProjectTarget::OutOfRoot;
                }
            }
            Component::Normal(part) => out.push(part),
            _ => return ProjectTarget::OutOfRoot,
        }
    }
    ProjectTarget::Path(out.to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <ProjectReference Include="..\Lib\Lib.csproj" />
    <ProjectReference Include="../Core/Core.fsproj;../Util/Util.csproj" />
    <ProjectReference Update="..\Lib\Lib.csproj" PrivateAssets="all" />
    <PackageReference Include="Serilog" Version="3.1.1" />
    <PackageReference Update="Newtonsoft.Json">
      <Version>13.0.3</Version>
    </PackageReference>
  </ItemGroup>
  <ItemGroup Condition="'$(Configuration)' == 'Debug'">
    <ProjectReference Include="../Diag/Diag.csproj" Condition="'$(OS)' == 'Windows_NT'" />
    <ProjectReference Include="$(SharedRoot)/Shared.csproj" />
  </ItemGroup>
  <ProjectExtensions><ProjectReference Include="not-an-item.csproj" /></ProjectExtensions>
</Project>"#;

    #[test]
    fn reads_include_update_conditions_and_lists() {
        let items = parse_items(FIXTURE).unwrap();
        let summary: Vec<(&str, &str, &str)> = items
            .iter()
            .map(|i| (i.item_type, i.operation, i.value.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("ProjectReference", "include", "..\\Lib\\Lib.csproj"),
                ("ProjectReference", "include", "../Core/Core.fsproj"),
                ("ProjectReference", "include", "../Util/Util.csproj"),
                ("ProjectReference", "update", "..\\Lib\\Lib.csproj"),
                ("PackageReference", "include", "Serilog"),
                ("PackageReference", "update", "Newtonsoft.Json"),
                ("ProjectReference", "include", "../Diag/Diag.csproj"),
                ("ProjectReference", "include", "$(SharedRoot)/Shared.csproj"),
            ]
        );
        assert_eq!(items[4].version.as_deref(), Some("3.1.1"));
        assert_eq!(items[5].version.as_deref(), Some("13.0.3"));
        assert_eq!(items[0].condition, None);
        assert_eq!(
            items[6].condition.as_deref(),
            Some("'$(Configuration)' == 'Debug' && '$(OS)' == 'Windows_NT'")
        );
        assert_eq!(items[0].line, 3);
    }

    #[test]
    fn rejects_dtd_and_malformed_xml_without_content() {
        let dtd = r#"<?xml version="1.0"?><!DOCTYPE p [<!ENTITY x "boom">]><Project>&x;</Project>"#;
        assert_eq!(parse_items(dtd).unwrap_err(), "dtd_rejected");
        assert_eq!(
            parse_items("<Project><ItemGroup>").unwrap_err(),
            "malformed_xml"
        );
    }

    #[test]
    fn resolves_lexically_and_refuses_to_guess() {
        assert_eq!(
            resolve_project_target("src/App/App.csproj", "..\\Lib\\Lib.csproj"),
            ProjectTarget::Path("src/Lib/Lib.csproj".to_string())
        );
        assert_eq!(
            resolve_project_target("App.csproj", "../Outside/O.csproj"),
            ProjectTarget::OutOfRoot
        );
        assert_eq!(
            resolve_project_target("a/A.csproj", "C:\\abs\\B.csproj"),
            ProjectTarget::OutOfRoot
        );
        assert_eq!(
            resolve_project_target("a/A.csproj", "$(Root)/B.csproj"),
            ProjectTarget::UnevaluatedExpression
        );
        assert_eq!(
            resolve_project_target("a/A.csproj", "../**/*.csproj"),
            ProjectTarget::Wildcard
        );
    }
}
