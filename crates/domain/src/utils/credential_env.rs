use std::fmt::Write;

const GENERATED_PASSWORD_BYTES: usize = 16;

pub fn is_database_name_env(name: &str) -> bool {
    name.ends_with("_DB") || name.ends_with("DATABASE")
}

pub fn is_password_env(name: &str) -> bool {
    name.contains("PASSWORD")
}

pub fn generate_password() -> std::io::Result<String> {
    let mut bytes = [0u8; GENERATED_PASSWORD_BYTES];
    getrandom::getrandom(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_database_name_variables_of_every_provider_are_recognised() {
        for name in [
            "POSTGRES_DB",
            "MYSQL_DATABASE",
            "CLICKHOUSE_DB",
            "MONGO_INITDB_DATABASE",
        ] {
            assert!(is_database_name_env(name), "{name}");
        }
    }

    #[test]
    fn mongodb_root_credentials_are_not_mistaken_for_the_database_name_because_of_initdb() {
        for name in [
            "MONGO_INITDB_ROOT_USERNAME",
            "MONGO_INITDB_ROOT_PASSWORD",
            "ELASTIC_PASSWORD",
            "ES_JAVA_OPTS",
            "discovery.type",
        ] {
            assert!(!is_database_name_env(name), "{name}");
        }
    }

    #[test]
    fn password_variables_of_every_provider_are_recognised() {
        for name in [
            "POSTGRES_PASSWORD",
            "MONGO_INITDB_ROOT_PASSWORD",
            "ELASTIC_PASSWORD",
        ] {
            assert!(is_password_env(name), "{name}");
        }
        assert!(!is_password_env("MONGO_INITDB_ROOT_USERNAME"));
    }

    #[test]
    fn a_generated_password_holds_128_random_bits_as_32_hex_characters() {
        let password = generate_password().unwrap();

        assert_eq!(password.len(), 32);
        assert!(password.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn two_generated_passwords_differ() {
        assert_ne!(generate_password().unwrap(), generate_password().unwrap());
    }
}
