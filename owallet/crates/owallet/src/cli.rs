//! Clap-derived CLI definition and environment-flag plumbing.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use owallet_config::{resolve, ConfigSelector};

#[derive(Debug, Parser)]
#[command(
    name = "owallet",
    version,
    about = "Overpay wallet CLI",
    propagate_version = true
)]
pub struct Cli {
    /// Path to an explicit `.owallet` config file (required if missing).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Use the built-in production environment defaults.
    #[arg(long, global = true)]
    pub prod: bool,

    /// Use the built-in dev environment defaults (internal `dev-envs` builds
    /// only; the flag is not registered in public release builds).
    #[cfg_attr(feature = "dev-envs", arg(long, global = true))]
    #[cfg_attr(not(feature = "dev-envs"), arg(skip))]
    pub dev: bool,

    /// Use the built-in staging environment defaults (internal `dev-envs`
    /// builds only; the flag is not registered in public release builds).
    #[cfg_attr(feature = "dev-envs", arg(long, global = true))]
    #[cfg_attr(not(feature = "dev-envs"), arg(skip))]
    pub staging: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize an encrypted wallet database at $OWALLET_DB_PATH or ~/.owallet/owallet.db.
    Init,

    /// Run one or more HTTP servers (dashboard + OAuth AS + /mcp).
    ///
    /// With no `--prod/--dev/--staging` flags, a single server runs using
    /// the process env (or built-in defaults). With multiple flags, one
    /// server is spawned per `.owallet` config — each one a separate
    /// tokio task on its own bind port.
    Serve {
        /// Override bind ports. Single value applies to the lone server;
        /// `9001,9002` maps positionally to the active configs.
        #[arg(long)]
        port: Option<String>,
        /// Bind host (overrides OWALLET_HOST). Applied to every server.
        #[arg(long)]
        host: Option<String>,
        /// Exit (locking the wallet) after this long with no requests,
        /// e.g. `30m`, `2h`, `90s`. A request or response stream still
        /// open counts as activity. `0` or unset: run until stopped.
        #[arg(long, value_name = "DURATION", value_parser = parse_idle_timeout_arg)]
        idle_timeout: Option<std::time::Duration>,
        /// Sign a browser on this machine into the dashboard as admin with
        /// no password. Only on a loopback bind, and only for requests to
        /// localhost, 127.0.0.1 or [::1]. Anything that can open the
        /// dashboard on this machine can then spend from the wallet.
        #[arg(long)]
        loopback_login: bool,
    },

    /// Generate a fresh BIP-39 seed phrase and store it.
    Generate {
        /// Mnemonic length: 12 or 24 words.
        #[arg(long, default_value_t = 24)]
        words: u8,
    },

    /// Import an existing BIP-39 mnemonic or hex private key.
    Import {
        /// Optional inline phrase or hex key. If omitted, the value is read
        /// from stdin (with prompt).
        #[arg(long)]
        mnemonic: Option<String>,

        /// Optional inline hex private key (with or without 0x prefix).
        #[arg(long, conflicts_with = "mnemonic")]
        private_key: Option<String>,

        /// Zcash wallet birthday (block height) to scan from. Defaults to the
        /// current chain tip; set this lower to recover Orchard funds received
        /// before the import (slower initial sync).
        #[arg(long, value_name = "HEIGHT")]
        zec_birthday: Option<u32>,
    },

    /// Pick which stored wallet is the default. With no argument, lists
    /// wallets interactively.
    Select {
        /// Wallet identifier (npub, address, or cached Overpay username).
        #[arg(value_name = "WALLET")]
        identifier: Option<String>,
    },

    /// Manage the per-wallet password used to log into the owallet dashboard
    /// (distinct from the database password that encrypts secrets at rest).
    Password {
        #[command(subcommand)]
        what: PasswordWhat,
    },

    /// Export key material for the default wallet (or `--npub <npub>`).
    Export {
        #[command(subcommand)]
        what: ExportWhat,
    },

    /// Show wallet metadata + (when a token is stored) the linked Overpay
    /// account info fetched live from the Rails API.
    Account {
        /// Show info for every stored wallet, not just the default.
        #[arg(long)]
        all: bool,
    },

    /// Link this wallet to an Overpay account. Shows a link and a code to
    /// approve on Overpay from any device, and waits for the approval.
    Authorize,

    /// Open the Overpay web UI using the stored OAuth token (one-time
    /// session URL).
    Login,

    /// Browse the Overpay marketplace.
    List {
        #[command(subcommand)]
        what: ListWhat,
    },

    /// Sign and broadcast a payment. With `--asset usdc` (default) sends an
    /// ERC-20 USDC transfer on the configured EVM chain; with `--asset zec`
    /// sends a shielded Orchard payment to a Zcash Unified Address.
    Send {
        /// Recipient address: an EVM `0x…` address for USDC, or a Zcash
        /// Unified Address (`u1…`) for ZEC.
        #[arg(long)]
        to: String,
        /// Amount to send in the asset's units (USDC or ZEC).
        #[arg(long)]
        amount: f64,
        /// Which asset to send.
        #[arg(long, value_enum, default_value_t = Asset::Usdc)]
        asset: Asset,
    },

    /// Sync the default wallet's Zcash (Orchard) state from lightwalletd and
    /// print the synced height + balance. ZEC_NETWORK / ZEC_LIGHTWALLETD_URL
    /// override the defaults.
    Sync,

    /// Show resolved URL/port configuration (or, with `--mcp`, the MCP
    /// install JSON blob).
    Config {
        /// Print the `.mcp.json` blob for installing into an MCP client.
        #[arg(long)]
        mcp: bool,
    },

    /// Load core marketplace credits via a Lightning invoice QR code.
    Credits {
        #[command(subcommand)]
        what: CreditsWhat,
    },

    /// Manage the wallet-scoped API keys that authenticate the `/v1`
    /// OpenAI-compatible provider endpoint.
    ProviderKey {
        #[command(subcommand)]
        what: ProviderKeyWhat,
    },

    /// Register owallet (+ the hosted Overpay MCP) with an MCP client
    /// config file. Targets one or more of Claude Code, OpenCode, Codex,
    /// at either local-project or user-global scope.
    Install {
        #[arg(long)]
        claude_local: bool,
        #[arg(long)]
        claude_global: bool,
        #[arg(long)]
        opencode_local: bool,
        #[arg(long)]
        opencode_global: bool,
        #[arg(long)]
        codex_local: bool,
        #[arg(long)]
        codex_global: bool,

        /// Override the owallet MCP port (default: OWALLET_PORT or 8765).
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CreditsWhat {
    /// Mint a Lightning invoice and display a QR code to scan from any
    /// Lightning wallet. With `--wait`, polls until payment is confirmed.
    Load {
        /// Amount to load in US cents (e.g. 500 = $5.00).
        #[arg(long)]
        amount_cents: i64,
        /// Poll the order until payment is confirmed, then exit.
        #[arg(long)]
        wait: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProviderKeyWhat {
    /// Mint a new provider key and print it. The raw key is shown this
    /// once only; owallet retains just a verifier.
    Create {
        /// Human-readable label shown in the dashboard key list.
        #[arg(long, default_value = "cli")]
        label: String,

        /// Grant the `spend` scope (unlocks the wallet spending tools on
        /// `/v1`: create_order / buy_credits / pay_order).
        #[arg(long)]
        spend: bool,

        /// Daily budget in USD (e.g. `5` or `5.50`) bounding everything
        /// the key costs. Omit for no limit.
        #[arg(long, value_name = "USD")]
        budget_usd: Option<String>,

        /// Mint for a specific wallet instead of the default.
        #[arg(long)]
        npub: Option<String>,

        /// Emit machine-readable JSON on stdout instead of prose.
        #[arg(long)]
        json: bool,
    },

    /// List provider keys for the default wallet (or `--npub <npub>`).
    List {
        #[arg(long)]
        npub: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ListWhat {
    /// Show marketplace listings.
    Marketplace {
        /// Filter by category.
        #[arg(long)]
        category: Option<String>,
        /// Filter by seller slug.
        #[arg(long)]
        seller: Option<String>,
        /// Continuation cursor returned from a previous page.
        #[arg(long)]
        cursor: Option<String>,
        /// Max results per page.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
}

#[derive(Debug, Subcommand)]
pub enum ExportWhat {
    /// Print the private key (default format: 0x-prefixed hex).
    Key {
        /// Output format.
        #[arg(long, value_enum, default_value_t = ExportFormat::Hex0x)]
        format: ExportFormat,

        /// Choose a non-default wallet by npub.
        #[arg(long)]
        npub: Option<String>,
    },
}

/// Payment asset for the `send` command.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Asset {
    /// ERC-20 USDC on the configured EVM chain (default).
    Usdc,
    /// Shielded Zcash (Orchard) to a Unified Address.
    Zec,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ExportFormat {
    /// Lowercase hex (no prefix).
    Hex,
    /// Lowercase hex with `0x` prefix (default).
    Hex0x,
    /// The original BIP-39 mnemonic if the wallet was stored as one.
    Mnemonic,
}

/// Resolve any `--config`/`--prod`/`--dev`/`--staging` flags and load the
/// resulting `.owallet` files into the process environment.
pub fn load_env_from_flags(args: &Cli) -> Result<(), owallet_config::ConfigError> {
    let selector = config_selector(args);
    // When `serve` is going to run with multiple configs, we deliberately
    // don't pollute the process env: each server resolves its own config in
    // isolation. For every other command (and single-config `serve`) the
    // standard env-population behaviour is correct.
    if let Command::Serve { .. } = args.command {
        if multi_config(args) {
            return Ok(());
        }
    }
    let configs = resolve(&selector)?;
    // Single active config: resolve the per-environment `OVERPAY_*_<POSTFIX>`
    // env vars into their unsuffixed forms (and clear any stale unsuffixed
    // ones) before applying defaults — matches `_apply_env_overrides` in
    // `wallet_mcp/cli.py`, which runs only when exactly one config is active.
    if configs.len() == 1 {
        owallet_config::apply_env_overrides(&configs[0].postfix());
    }
    owallet_config::load_resolved_into_env(&configs)
}

pub fn config_selector(args: &Cli) -> ConfigSelector {
    ConfigSelector {
        explicit: args.config.clone(),
        prod: args.prod,
        dev: args.dev,
        staging: args.staging,
    }
}

/// True when the user asked for more than one `.owallet` config.
pub fn multi_config(args: &Cli) -> bool {
    [args.prod, args.dev, args.staging]
        .iter()
        .filter(|b| **b)
        .count()
        > 1
}

#[derive(clap::Subcommand, Debug)]
pub enum PasswordWhat {
    /// Set or replace the wallet's dashboard password. Prompts twice;
    /// `OWALLET_WALLET_PASSWORD` short-circuits the prompt.
    Set {
        /// Choose a non-default wallet by npub.
        #[arg(long, value_name = "NPUB")]
        npub: Option<String>,
    },
}

/// clap parser for `serve --idle-timeout`. `0` becomes `None` at the call
/// site (a zero duration means "no timeout").
fn parse_idle_timeout_arg(value: &str) -> Result<std::time::Duration, String> {
    owallet_http::parse_idle_timeout(value).map(|d| d.unwrap_or_default())
}
