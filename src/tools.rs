use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub mutating: bool,
    pub inputs: &'static [&'static str],
}

pub const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "list_apps",
        description: "List catalog applications with their lifecycle state.",
        mutating: false,
        inputs: &[],
    },
    ToolSpec {
        name: "get_app_detail",
        description: "Read one application's version, install path, and health.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "plan_install",
        description: "Resolve the installation method and show the plan without changing the machine.",
        mutating: false,
        inputs: &["app_id", "method_id", "allow_advanced", "allow_elevation"],
    },
    ToolSpec {
        name: "install_app",
        description: "Install an application using the selected method.",
        mutating: true,
        inputs: &[
            "app_id",
            "method_id",
            "allow_advanced",
            "allow_elevation",
            "origin",
            "confirmed",
        ],
    },
    ToolSpec {
        name: "start_app",
        description: "Start an installed application.",
        mutating: true,
        inputs: &["app_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "stop_app",
        description: "Stop a running application.",
        mutating: true,
        inputs: &["app_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "uninstall_preview",
        description: "Preview paths, packages, containers, and volumes affected by uninstall.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "uninstall_app",
        description: "Uninstall an application while keeping user data.",
        mutating: true,
        inputs: &["app_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "list_jobs",
        description: "List lifecycle jobs for an application.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "get_bom",
        description: "Read the bill of materials for an installed application.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "open_url",
        description: "Open a URL declared by an application's usage section.",
        mutating: false,
        inputs: &["app_id", "url"],
    },
    ToolSpec {
        name: "open_local_url",
        description: "Open a detected local URL in the system browser.",
        mutating: false,
        inputs: &["url"],
    },
    ToolSpec {
        name: "usage_check",
        description: "Validate and verify an installed application's usage entry points.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "get_usage_report",
        description: "Read stored usage verification results for an application.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "discover_usage",
        description: "Detect likely usage entry points for a running application.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "reinfer_usage",
        description: "Re-infer category and launch usage for an imported recipe.",
        mutating: true,
        inputs: &["app_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "get_method_settings",
        description: "Read the install-tier priority settings.",
        mutating: false,
        inputs: &[],
    },
    ToolSpec {
        name: "save_method_settings",
        description: "Change the install-tier priority settings.",
        mutating: true,
        inputs: &["settings", "origin", "confirmed"],
    },
    ToolSpec {
        name: "get_install_root",
        description: "Read the directory new applications are installed into.",
        mutating: false,
        inputs: &[],
    },
    ToolSpec {
        name: "save_install_root",
        description: "Change the install root used for new installations.",
        mutating: true,
        inputs: &["path", "origin", "confirmed"],
    },
    ToolSpec {
        name: "get_container_diagnostics",
        description: "Read a container application's runtime status and recent logs.",
        mutating: false,
        inputs: &["app_id"],
    },
    ToolSpec {
        name: "get_job_log",
        description: "Read the persisted log of a lifecycle job.",
        mutating: false,
        inputs: &["job_id"],
    },
    ToolSpec {
        name: "preview_recipe",
        description: "Fetch and validate a recipe without importing it.",
        mutating: false,
        inputs: &["url"],
    },
    ToolSpec {
        name: "import_recipe",
        description: "Add a reviewed recipe to the local catalog, optionally recording the chosen install method.",
        mutating: true,
        inputs: &["url", "sha256", "method_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "sync_community_catalog",
        description: "Fetch, verify and cache the signed community catalog index.",
        mutating: true,
        inputs: &[],
    },
    ToolSpec {
        name: "remove_app",
        description: "Remove an application from the catalog when it is not installed.",
        mutating: true,
        inputs: &["app_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "save_start_command",
        description: "Set or clear the command the Start action runs for an installed app.",
        mutating: true,
        inputs: &["app_id", "command", "origin", "confirmed"],
    },
    ToolSpec {
        name: "detect_start_commands",
        description: "Suggest long-running start commands by probing an installed executable's help.",
        mutating: false,
        inputs: &["app_id", "origin", "confirmed"],
    },
    ToolSpec {
        name: "test_start_command",
        description: "Run a candidate start command in a bounded sandbox and report whether it stays alive.",
        mutating: true,
        inputs: &["app_id", "command", "origin", "confirmed"],
    },
    ToolSpec {
        name: "apply_start_contract",
        description: "Store a verified start command, health check and detach mode in an imported recipe.",
        mutating: true,
        inputs: &["app_id", "command", "health", "detach", "stop_command", "origin", "confirmed"],
    },
    ToolSpec {
        name: "preview_bundle",
        description: "Validate an easyai.json bundle without importing it.",
        mutating: false,
        inputs: &["json"],
    },
    ToolSpec {
        name: "import_bundle",
        description: "Add the recipes from an easyai.json bundle to the local catalog.",
        mutating: true,
        inputs: &["json", "origin", "confirmed"],
    },
    ToolSpec {
        name: "export_bundle",
        description: "Write the installed applications to an easyai.json bundle.",
        mutating: true,
        inputs: &["origin", "confirmed"],
    },
];

pub fn spec(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|tool| tool.name == name)
}

pub fn authorize(tool: &str, origin: &str, confirmed: bool) -> Result<(), String> {
    let spec = spec(tool).ok_or_else(|| format!("Unknown tool '{tool}'."))?;
    match origin {
        "ui" => Ok(()),
        "assistant" if spec.mutating && !confirmed => Err(format!(
            "Assistant-initiated '{tool}' requires explicit confirmation."
        )),
        "assistant" => Ok(()),
        other => Err(format!("Unsupported tool origin '{other}'.")),
    }
}

#[cfg(test)]
mod tests {
    use super::{authorize, spec, TOOLS};

    #[test]
    fn registry_covers_lifecycle_operations() {
        for name in [
            "install_app",
            "start_app",
            "stop_app",
            "uninstall_preview",
            "uninstall_app",
            "plan_install",
            "get_app_detail",
            "get_container_diagnostics",
            "get_job_log",
            "preview_recipe",
            "import_recipe",
            "sync_community_catalog",
            "remove_app",
            "save_start_command",
            "detect_start_commands",
            "test_start_command",
            "apply_start_contract",
            "preview_bundle",
            "import_bundle",
            "export_bundle",
            "open_url",
            "open_local_url",
            "get_bom",
            "get_method_settings",
            "save_method_settings",
            "usage_check",
            "get_usage_report",
            "discover_usage",
            "reinfer_usage",
        ] {
            assert!(spec(name).is_some(), "missing tool {name}");
        }
    }

    #[test]
    fn ui_calls_are_allowed() {
        assert!(authorize("install_app", "ui", false).is_ok());
    }

    #[test]
    fn unconfirmed_assistant_mutation_is_rejected() {
        let err = authorize("start_app", "assistant", false).unwrap_err();
        assert!(err.contains("confirmation"), "{err}");
    }

    #[test]
    fn confirmed_assistant_mutation_is_allowed() {
        assert!(authorize("start_app", "assistant", true).is_ok());
    }

    #[test]
    fn assistant_read_only_calls_are_allowed() {
        assert!(authorize("list_apps", "assistant", false).is_ok());
        assert!(authorize("get_job_log", "assistant", false).is_ok());
    }

    #[test]
    fn unknown_tool_is_rejected() {
        assert!(authorize("run_shell", "ui", true).is_err());
    }

    #[test]
    fn unknown_origin_is_rejected() {
        assert!(authorize("list_apps", "other", true).is_err());
    }

    #[test]
    fn registry_is_not_empty() {
        assert!(!TOOLS.is_empty());
    }
}
