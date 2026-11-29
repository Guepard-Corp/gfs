pub const SEALED_HBA_DIR: &str = "/gfs-hba";
pub const SEALED_HBA_FILE: &str = "pg_hba.conf";
pub const SEALED_HBA_PATH: &str = "/gfs-hba/pg_hba.conf";

pub const LOCAL_LOGIN_RULES: [&str; 3] = [
    "local all all scram-sha-256",
    "host all all 127.0.0.1/32 scram-sha-256",
    "host all all ::1/128 scram-sha-256",
];

pub const REMOTE_LOGIN_RULE: &str = "host all all all scram-sha-256";

pub fn hba_file_content(rules: &[&str]) -> String {
    rules.iter().map(|rule| format!("{rule}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_local_login_asks_for_a_scram_password() {
        assert_eq!(
            hba_file_content(&LOCAL_LOGIN_RULES),
            "local all all scram-sha-256\n\
             host all all 127.0.0.1/32 scram-sha-256\n\
             host all all ::1/128 scram-sha-256\n"
        );
    }

    #[test]
    fn no_rule_trusts_a_connection() {
        let rules = [&LOCAL_LOGIN_RULES[..], &[REMOTE_LOGIN_RULE]].concat();

        assert!(rules.iter().all(|rule| rule.ends_with(" scram-sha-256")));
        assert!(!hba_file_content(&rules).contains("trust"));
    }

    #[test]
    fn the_file_path_is_the_directory_and_the_file_name() {
        assert_eq!(
            SEALED_HBA_PATH,
            format!("{SEALED_HBA_DIR}/{SEALED_HBA_FILE}")
        );
    }
}
