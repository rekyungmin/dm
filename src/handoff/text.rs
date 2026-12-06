pub(crate) fn choice_label(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(150).collect()
}

pub(super) fn redact(text: &str) -> String {
    let mut private_key = false;
    text.split('\n')
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.contains("-----begin ") && lower.contains("private key-----") {
                private_key = true;
            }
            if private_key {
                if lower.contains("-----end ") && lower.contains("private key-----") {
                    private_key = false;
                }
                return "[private key omitted]";
            }
            let assignment = line.contains('=') || line.contains(':');
            let sensitive = [
                "bearer ",
                "sk-ant-",
                "sk-proj-",
                "ghp_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
                || (assignment
                    && [
                        "api_key",
                        "api-key",
                        "apikey",
                        "access_token",
                        "refresh_token",
                        "client_secret",
                        "secret_access_key",
                        "password",
                        "authorization",
                        "private_key",
                    ]
                    .iter()
                    .any(|name| lower.contains(name)));
            if sensitive {
                "[credential omitted]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hides_credential_assignments_and_private_key_blocks() {
        let input = "Keep auth tests\nAPI_KEY=private-example\n-----BEGIN PRIVATE KEY-----\nhidden\n-----END PRIVATE KEY-----\nContinue";
        let clean = redact(input);
        assert!(clean.starts_with("Keep auth tests"));
        assert!(clean.ends_with("Continue"));
        assert!(!clean.contains("hidden") && !clean.contains("private-example"));
    }
}
