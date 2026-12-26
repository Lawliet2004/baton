//! Best-effort removal of secrets from diffs, check output and records.

use std::sync::LazyLock;

use regex::Regex;

const MARK: &str = "[REDACTED]";

/// Each pattern keeps its first group, if it has one, and replaces the rest.
static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
        r"\bgh[pousr]_[A-Za-z0-9]{30,}",
        r"\bgithub_pat_[A-Za-z0-9_]{30,}",
        r"\bglpat-[A-Za-z0-9_-]{20,}",
        r"\bnpm_[A-Za-z0-9]{30,}",
        r"\bxox[a-z]-[A-Za-z0-9-]{10,}",
        r"\bAIza[0-9A-Za-z_-]{35}",
        r"\bsk-[A-Za-z0-9_-]{20,}",
        r"\b[sr]k_(?:live|test)_[A-Za-z0-9]{16,}",
        r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*",
        r"(?i)(\b(?:bearer|authorization:\s*basic)\s+)[A-Za-z0-9+/_.=-]{16,}",
        // The password in scheme://user:password@host
        r"(\b[a-zA-Z][a-zA-Z0-9+.-]*://[^\s:/@]*:)[^\s/@]+@",
        // A quoted value given to something named like a secret.
        r#"(?i)([a-z0-9_-]*(?:password|passwd|secret|token|api_?-?key|access_?-?key|private_?-?key)["']?\s*[:=]\s*)(?:"[^"\s]{8,}"|'[^'\s]{8,}')"#,
        // DATABASE_PASSWORD=value, as in environment files.
        r"(\b[A-Z0-9_]*(?:PASSWORD|PASSWD|SECRET|TOKEN|KEY)[A-Z0-9_]*=)[^\s$(){}]{8,}",
    ]
    .iter()
    // Every pattern is compiled by a test, so none is silently missing.
    .filter_map(|pattern| Regex::new(pattern).ok())
    .collect()
});

pub fn redact(text: &str) -> String {
    let mut text = text.to_string();
    for pattern in PATTERNS.iter() {
        if pattern.is_match(&text) {
            let replaced = pattern.replace_all(&text, |found: &regex::Captures| {
                let kept = found.get(1).map_or("", |group| group.as_str());
                format!("{kept}{MARK}")
            });
            text = replaced.into_owned();
        }
    }
    text
}

/// Whether a file is likely to hold secrets, judging by its name.
pub fn is_secret_file(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let name = name.to_ascii_lowercase();
    if name == ".env" || name.starts_with(".env.") {
        let template = ["example", "sample", "template"];
        return !template.iter().any(|end| name.ends_with(end));
    }
    const NAMES: [&str; 9] = [
        ".netrc",
        "_netrc",
        ".npmrc",
        ".pypirc",
        ".pgpass",
        ".htpasswd",
        ".git-credentials",
        "credentials",
        "credentials.json",
    ];
    const ENDINGS: [&str; 15] = [
        ".env",
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".crt",
        ".cer",
        ".der",
        ".kdbx",
        ".ovpn",
        ".ppk",
        ".tfstate",
        ".tfvars",
    ];
    const STARTS: [&str; 6] = [
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "secrets.",
        "service-account",
    ];
    NAMES.contains(&name.as_str())
        || ENDINGS.iter().any(|end| name.ends_with(end))
        || STARTS.iter().any(|start| name.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_common_tokens() {
        assert_eq!(PATTERNS.len(), 15, "a pattern failed to compile");
        let body = "a1B2".repeat(10);
        for secret in [
            "AKIAIOSFODNN7EXAMPLE".to_string(),
            format!("ghp_{body}"),
            format!("github_pat_{body}"),
            format!("sk-ant-{body}"),
            format!("Authorization: Bearer {body}"),
            format!("postgres://app:{body}@db/x"),
            format!("password = \"{body}\""),
            format!("\"api_key\": '{body}'"),
            format!("DB_PASSWORD={body}"),
            format!("eyJ{body}.eyJ{body}.{body}"),
            format!("-----BEGIN RSA PRIVATE KEY-----\n+{body}\n-----END RSA PRIVATE KEY-----"),
            format!("-----BEGIN PRIVATE KEY-----\n{body} and cut off"),
        ] {
            let clean = redact(&format!("before {secret} "));
            assert!(clean.contains(MARK), "{clean}");
            assert!(!clean.contains(&body), "{clean}");
            assert!(!clean.contains("AKIAIOSFODNN7"), "{clean}");
            assert!(clean.starts_with("before "), "{clean}");
        }
    }

    #[test]
    fn leaves_ordinary_code_alone() {
        for code in [
            "let token = parse_token(input);",
            "if password.is_empty() { return; }",
            "see https://example.com:8080/path@v1",
            "KEY=$(cat file)",
            "test parser::handles_token ... FAILED",
        ] {
            assert_eq!(redact(code), code);
        }
    }

    #[test]
    fn knows_secret_file_names() {
        for path in [
            ".env",
            "a/.env.local",
            "tls/server.KEY",
            "id_rsa",
            "x/credentials",
        ] {
            assert!(is_secret_file(path), "{path}");
        }
        for path in [
            ".env.example",
            "src/key.rs",
            "keyboard.ts",
            "environment.md",
        ] {
            assert!(!is_secret_file(path), "{path}");
        }
    }
}
