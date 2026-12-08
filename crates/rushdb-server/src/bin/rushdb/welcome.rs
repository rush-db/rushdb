//! What `rushdb up` prints once the node listens with its store open: where
//! it listens, what to do next, and a prompt to paste into a coding agent.
//! `rushdb serve` prints the banner alone: the logo and where it listens.

use std::io::IsTerminal;

const LOGO: &str = r"   ____            _     ____  ____
  |  _ \ _   _ ___| |__ |  _ \| __ )
  | |_) | | | / __| '_ \| | | |  _ \
  |  _ <| |_| \__ \ | | | |_| | |_) |
  |_| \_\\__,_|___/_| |_|____/|____/";
const QUOTE: &str = "Resist the entropy. (c)";
const AGENT_DOCS: &str = "https://docs.rushdb.com/connect/mcp/";
const QUICKSTART: &str = "https://docs.rushdb.com/engine/getting-started/quickstart/";
const DOCS: &str = "https://docs.rushdb.com/";

/// The node `up` started, as the welcome shows it.
pub struct Welcome {
    /// Base URL of the HTTP endpoint.
    pub http: String,
    /// Other transports that are on: `(name, url)`.
    pub transports: Vec<(&'static str, String)>,
    pub data_dir: Option<String>,
    /// The node runs on a token other than the local default.
    pub custom_token: bool,
}

impl Welcome {
    pub fn of(at: &crate::serve::Listening) -> Self {
        let host = local_host(&at.listen);
        let scheme = if at.tls { "https" } else { "http" };
        let mut transports = Vec::new();
        if at.pgwire_port != 0 {
            transports.push((
                "Postgres",
                format!("postgresql://{host}:{}", at.pgwire_port),
            ));
        }
        if at.bolt_port != 0 {
            transports.push(("Bolt", format!("bolt://{host}:{}", at.bolt_port)));
        }
        if at.grpc_port != 0 {
            transports.push(("gRPC", format!("{host}:{}", at.grpc_port)));
        }
        Self {
            http: format!("{scheme}://{host}:{}", at.http_port),
            transports,
            data_dir: at.data_dir.as_ref().map(|d| d.display().to_string()),
            custom_token: at.custom_token,
        }
    }

    /// The full welcome; `fancy` (a terminal) adds the logo and the box
    /// around the agent prompt.
    pub fn render(&self, fancy: bool) -> String {
        let version = env!("CARGO_PKG_VERSION");
        let mut out = Vec::new();
        if fancy {
            out.push(format!("{LOGO}   {version} · up and running"));
        } else {
            out.push(format!("RushDB {version} · up and running"));
        }
        out.push(String::new());
        out.extend(self.rows());
        out.push(String::new());
        let arrow = if fancy { "→" } else { "-" };
        for (what, where_) in [
            ("Connect your agent", AGENT_DOCS),
            ("Quickstart", QUICKSTART),
            ("Check it's ready", "rushdb health --ready"),
        ] {
            out.push(format!("  {arrow} {what:<21} {where_}"));
        }
        out.push(String::new());
        out.push("  Paste this into your coding agent:".to_owned());
        out.push(String::new());
        let prompt = self.agent_prompt();
        let width = prompt.iter().map(|l| l.chars().count()).max().unwrap_or(0) + 2;
        if fancy {
            out.push(format!("  ┌{}┐", "─".repeat(width)));
            for line in &prompt {
                let pad = width - 2 - line.chars().count();
                out.push(format!("  │ {line}{} │", " ".repeat(pad)));
            }
            out.push(format!("  └{}┘", "─".repeat(width)));
        } else {
            out.extend(prompt.iter().map(|line| format!("    {line}")));
        }
        out.push(String::new());
        let stop = "Ctrl+C to stop";
        let gap = (width + 2).saturating_sub(stop.len() + QUOTE.len()).max(2);
        out.push(format!("  {stop}{}{QUOTE}", " ".repeat(gap)));
        out.join("\n")
    }

    /// The banner `serve` prints: the logo, the version and where the node
    /// listens. No next steps: `serve` runs under supervisors and in
    /// containers, where its output is a log read later.
    pub fn render_banner(&self) -> String {
        let mut out = vec![
            format!("{LOGO}   {} · listening", env!("CARGO_PKG_VERSION")),
            String::new(),
        ];
        out.extend(self.rows());
        out.join("\n")
    }

    /// The addresses on the left, the data directory and token on the right.
    fn rows(&self) -> Vec<String> {
        let token = if self.custom_token {
            "set (--token or RUSHDB_TOKEN)".to_owned()
        } else {
            format!("{} (default)", rushdb_server::DEFAULT_TOKEN)
        };
        let left: Vec<(&str, &str)> = std::iter::once(("HTTP", self.http.as_str()))
            .chain(self.transports.iter().map(|(n, u)| (*n, u.as_str())))
            .collect();
        let right: Vec<(&str, &str)> = self
            .data_dir
            .iter()
            .map(|d| ("Data", d.as_str()))
            .chain(std::iter::once(("Token", token.as_str())))
            .collect();
        (0..left.len().max(right.len()))
            .map(|row| {
                let line = match left.get(row) {
                    Some((name, value)) => format!("  {name:<9} {value:<29}"),
                    None => " ".repeat(41),
                };
                let line = match right.get(row) {
                    Some((name, value)) => format!("{line}  {name:<6} {value}"),
                    None => line,
                };
                line.trim_end().to_owned()
            })
            .collect()
    }

    /// One line, for `up --quiet`.
    pub fn render_quiet(&self) -> String {
        format!(
            "RushDB {} up · {} · {QUOTE}",
            env!("CARGO_PKG_VERSION"),
            self.http
        )
    }

    /// The setup prompt for a coding agent, with this node's URL. A custom
    /// token is referred to by its variable, never printed.
    fn agent_prompt(&self) -> Vec<String> {
        let token = if self.custom_token {
            "$RUSHDB_TOKEN"
        } else {
            rushdb_server::DEFAULT_TOKEN
        };
        vec![
            "Use RushDB as this project's database.".to_owned(),
            "1. Install the MCP server @rushdb/mcp-server in direct mode:".to_owned(),
            "   RUSHDB_MODE=direct".to_owned(),
            format!("   RUSHDB_ENGINE_URL={}", self.http),
            format!("   RUSHDB_ENGINE_TOKEN={token}"),
            "2. Read the schema catalog before writing any query; use only".to_owned(),
            "   labels and fields that exist.".to_owned(),
            format!("3. Docs: {DOCS}"),
        ]
    }
}

/// The address a local client reaches a node listening on `listen` at: a
/// wildcard address becomes loopback, an IPv6 address gets brackets.
fn local_host(listen: &str) -> String {
    match listen {
        "" | "0.0.0.0" => "127.0.0.1".to_owned(),
        "::" | "[::]" => "[::1]".to_owned(),
        ip if ip.contains(':') && !ip.starts_with('[') => format!("[{ip}]"),
        other => other.to_owned(),
    }
}

/// Print the welcome: the full one on a terminal, plain when piped, one line
/// when `quiet`.
pub fn print(welcome: &Welcome, quiet: bool) {
    let text = if quiet {
        welcome.render_quiet()
    } else {
        welcome.render(std::io::stdout().is_terminal())
    };
    println!("{text}");
}

/// Print the banner of `serve`.
pub fn print_banner(welcome: &Welcome) {
    println!("{}", welcome.render_banner());
}

#[cfg(test)]
mod tests {
    use super::{local_host, Welcome};

    fn node(custom_token: bool) -> Welcome {
        Welcome {
            http: "http://127.0.0.1:3000".to_owned(),
            transports: vec![("Postgres", "postgresql://127.0.0.1:5432".to_owned())],
            data_dir: Some("./.rushdb".to_owned()),
            custom_token,
        }
    }

    #[test]
    fn the_welcome_shows_the_node_next_steps_and_an_agent_prompt() {
        let text = node(false).render(true);
        for expected in [
            "up and running",
            "  HTTP      http://127.0.0.1:3000          Data   ./.rushdb",
            "  Postgres  postgresql://127.0.0.1:5432    Token  local-token (default)",
            "→ Connect your agent    https://docs.rushdb.com/connect/mcp/",
            "→ Check it's ready      rushdb health --ready",
            "│    RUSHDB_ENGINE_URL=http://127.0.0.1:3000",
            "│    RUSHDB_ENGINE_TOKEN=local-token",
            "Resist the entropy. (c)",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        // Every boxed line has the same width.
        let widths: Vec<usize> = text
            .lines()
            .filter(|l| l.trim_start().starts_with(['┌', '│', '└']))
            .map(|l| l.chars().count())
            .collect();
        assert!(
            widths.len() > 2 && widths.iter().all(|w| *w == widths[0]),
            "{widths:?}"
        );
    }

    #[test]
    fn a_custom_token_is_never_printed() {
        let text = node(true).render(true);
        assert!(
            text.contains("Token  set (--token or RUSHDB_TOKEN)"),
            "{text}"
        );
        assert!(text.contains("RUSHDB_ENGINE_TOKEN=$RUSHDB_TOKEN"), "{text}");
        assert!(!text.contains("local-token"), "{text}");
    }

    #[test]
    fn piped_output_is_plain_and_quiet_is_one_line() {
        let text = node(false).render(false);
        assert!(text.starts_with("RushDB "), "{text}");
        assert!(!text.contains(['┌', '│', '→', '\\']), "{text}");
        assert!(text.contains("    RUSHDB_MODE=direct"), "{text}");
        let quiet = node(false).render_quiet();
        assert_eq!(quiet.lines().count(), 1);
        assert!(quiet.contains("http://127.0.0.1:3000") && quiet.contains("Resist the entropy"));
    }

    #[test]
    fn the_serve_banner_is_the_logo_and_the_addresses_alone() {
        let text = node(false).render_banner();
        assert!(text.starts_with(super::LOGO), "{text}");
        for expected in [
            " · listening",
            "  HTTP      http://127.0.0.1:3000          Data   ./.rushdb",
            "  Postgres  postgresql://127.0.0.1:5432    Token  local-token (default)",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(
            !text.contains("Paste this") && !text.contains("Ctrl+C"),
            "{text}"
        );
        assert!(
            !node(true).render_banner().contains("local-token"),
            "a custom token is never printed"
        );
    }

    #[test]
    fn the_welcome_shows_the_bound_node_not_the_flags() {
        // As `serve::run` reports it after a stored config.yml moved the
        // node to port 4000 and only Bolt is on.
        let at = crate::serve::Listening {
            listen: "0.0.0.0".to_owned(),
            tls: true,
            http_port: 4000,
            pgwire_port: 0,
            grpc_port: 0,
            bolt_port: 7687,
            data_dir: Some("/srv/rushdb".into()),
            custom_token: true,
        };
        let welcome = Welcome::of(&at);
        assert_eq!(welcome.http, "https://127.0.0.1:4000");
        assert_eq!(
            welcome.transports,
            vec![("Bolt", "bolt://127.0.0.1:7687".to_owned())]
        );
        assert_eq!(welcome.data_dir.as_deref(), Some("/srv/rushdb"));
        assert!(welcome.custom_token);
    }

    #[test]
    fn wildcard_and_ipv6_listen_addresses_become_reachable_hosts() {
        assert_eq!(local_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(local_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(local_host("::"), "[::1]");
        assert_eq!(local_host("[::]"), "[::1]");
        assert_eq!(local_host("::1"), "[::1]");
        assert_eq!(local_host("192.168.1.5"), "192.168.1.5");
    }
}
