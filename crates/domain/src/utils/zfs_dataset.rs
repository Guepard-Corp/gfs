pub fn is_gfs_dataset_name(name: &str) -> bool {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    let generated = |token: &str| {
        token.split('-').count() <= 2
            && token
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    if let Some(token) = leaf
        .strip_prefix("gfsco-")
        .or_else(|| leaf.strip_prefix("gfsws-"))
    {
        return generated(token);
    }
    leaf.strip_prefix("gfs-").is_some_and(|token| {
        matches!(token.len(), 32 | 64) && token.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

#[cfg(test)]
mod tests {
    use super::is_gfs_dataset_name;

    #[test]
    fn only_names_gfs_generates_are_recognised() {
        let hash = "a1".repeat(32);
        for ours in [
            format!("pool/r/gfs-{hash}"),
            format!("pool/gfs-{}", "0f".repeat(16)),
            "pool/r/gfsws-4121-1766140000000000000".to_string(),
            "pool/gfsco-7-9".to_string(),
        ] {
            assert!(is_gfs_dataset_name(&ours), "{ours}");
        }
        for foreign in [
            "pool/gfs",
            "pool/gfsdata",
            "pool/gfs-backups",
            "pool/gfsws-production",
            "pool/gfsco-",
            "pool/gfsws-1-2/children",
            "pool/r",
        ] {
            assert!(!is_gfs_dataset_name(foreign), "{foreign}");
        }
    }
}
