pub const MANAGEMENT_PGPASS_DIR: &str = "/run/guepard/pg";
pub const MANAGEMENT_PGPASS_FILE: &str = "pgpass";
pub const MANAGEMENT_PGPASS_PATH: &str = "/run/guepard/pg/pgpass";
pub const PGPASSFILE_ENV: &str = "PGPASSFILE";
pub const POSTGRES_PASSWORD_ENV: &str = "POSTGRES_PASSWORD";

pub fn pgpass_line(password: &str) -> Option<String> {
    if password.is_empty() || password.contains(['\n', '\r']) {
        return None;
    }
    let mut escaped = String::with_capacity(password.len());
    for character in password.chars() {
        if matches!(character, ':' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    Some(format!("*:*:*:*:{escaped}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_password_matches_every_host_port_database_and_user() {
        assert_eq!(pgpass_line("s3cret").as_deref(), Some("*:*:*:*:s3cret\n"));
    }

    #[test]
    fn colons_and_backslashes_are_escaped_so_libpq_reads_the_password_back() {
        assert_eq!(
            pgpass_line(r"a:b\c").as_deref(),
            Some("*:*:*:*:a\\:b\\\\c\n")
        );
    }

    #[test]
    fn an_empty_password_has_no_line() {
        assert_eq!(pgpass_line(""), None);
    }

    #[test]
    fn a_password_with_a_line_break_has_no_line_because_the_format_cannot_hold_it() {
        assert_eq!(pgpass_line("a\nb"), None);
        assert_eq!(pgpass_line("a\rb"), None);
    }

    #[test]
    fn the_file_path_is_the_directory_and_the_file_name() {
        assert_eq!(
            MANAGEMENT_PGPASS_PATH,
            format!("{MANAGEMENT_PGPASS_DIR}/{MANAGEMENT_PGPASS_FILE}")
        );
    }
}
