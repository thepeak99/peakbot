// Shared TS types for the Settings SPA — verbatim from the 0.24 config.
// These are the wire contract with the Settings
// API and are NOT to be re-shaped by the settings builders.

export type Scope = "global" | "repo";
export type Seg = string | number;

export interface ConfigErr {
  file: Scope;
  path: Seg[];
  message: string;
}

export interface SettingsMeta {
  needs_setup: boolean;
  /** P4: true for cloud-only configs (no local profiles, general.cloud set).
   *  Optional — older servers omit it ⇒ the SPA treats it as false. */
  cloud_only?: boolean;
  legacy_layout: boolean;
  migrate_error: string | null;
  settings_available: boolean;
  global_path: string;
  repo_path: string;
  repo_exists: boolean;
  builtin_tools: string[];
  tab_names: string[];
  skills: string[];
  builtin_persona: string;
  mcp_status: { name: string; state: "connected" | "failed" | "disabled" }[];
  boot: {
    /** What THIS server can do: `"full"` (host build) or `"local"` (phone
     *  build — no MCP/profile/system panes). Optional:
     *  old servers omit it ⇒ the SPA treats it as `"full"`. Lives in the
     *  `boot` block on the wire (pinned cross-side by
     *  tests/fixtures/settings_boot_local.json via editionFixture.test.ts
     *  and tests/edition_settings.rs). */
    edition?: "full" | "local";
    bind: string;
    token_source: "config" | "env" | "cli" | "none";
    tls: boolean;
  };
  facts: {
    os: string;
    arch: string;
    exe_path: string;
    data_dir: string;
    version: string;
    install: unknown;
  };
}

export interface ConfigText {
  scope: Scope;
  path: string;
  exists: boolean;
  text: string;
  sha256: string | null;
}

export type ValidateRes =
  | { ok: true; restart_required: string[]; warnings: string[] }
  | { error: string; errors: ConfigErr[] };

export interface PutOk {
  path: string;
  backup: string | null;
  sha256: string;
  restart_required: string[];
  applies_on_next_new: true;
}
