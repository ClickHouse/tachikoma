use std::path::PathBuf;

use crate::Result;
use crate::cli::output::{OutputMode, print_success};
use crate::config::ConfigLoader;

pub async fn run(
    edit: bool,
    schema: bool,
    loader: &dyn ConfigLoader,
    repo_root: Option<PathBuf>,
    mode: OutputMode,
) -> Result<()> {
    if schema {
        let schema_obj = schemars::schema_for!(crate::config::schema::PartialConfig);
        let json = serde_json::to_string_pretty(&schema_obj).map_err(|e| {
            crate::TachikomaError::Config(format!("Failed to serialize schema: {e}"))
        })?;
        println!("{json}");
        return Ok(());
    }

    if edit {
        let config_path = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("~/.config"))
            .join("tachikoma")
            .join("config.toml");

        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
        let status = std::process::Command::new(&editor)
            .arg(&config_path)
            .status()
            .map_err(|e| crate::TachikomaError::Config(format!("Failed to open editor: {e}")))?;

        if !status.success() {
            return Err(crate::TachikomaError::Config(
                "Editor exited with error".to_string(),
            ));
        }
        return Ok(());
    }

    let config = loader.load(repo_root).await?;
    let data = serde_json::to_value(&config)
        .map_err(|e| crate::TachikomaError::Config(format!("Failed to serialize config: {e}")))?;

    print_success(mode, "Current configuration", Some(data));
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_schema_generates_valid_json() {
        let schema = schemars::schema_for!(crate::config::schema::PartialConfig);
        let json = serde_json::to_value(&schema).unwrap();
        // Should be a JSON Schema object with properties
        assert!(json.is_object(), "schema root must be an object");
        assert!(
            json.get("properties").is_some(),
            "schema must have a 'properties' key"
        );
        let props = json.get("properties").unwrap();
        // Spot-check that known fields are in the schema
        assert!(props.get("base_image").is_some(), "base_image missing");
        assert!(props.get("vm_cpus").is_some(), "vm_cpus missing");
        assert!(
            props.get("credential_proxy").is_some(),
            "credential_proxy missing"
        );
        assert!(
            props.get("install_codex").is_some(),
            "install_codex missing"
        );
        assert!(props.get("worktree_dir").is_some(), "worktree_dir missing");
        assert!(
            props.get("auto_destroy_after_hours").is_some(),
            "auto_destroy_after_hours missing"
        );
    }
}
