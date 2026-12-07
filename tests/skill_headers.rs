//! Strict YAML readers (Codex) drop a skill whose front matter has an unquoted ": ".

#[test]
fn skill_headers_are_valid_for_strict_yaml() {
    let skills = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    for dir in std::fs::read_dir(skills).unwrap() {
        let path = dir.unwrap().path().join("SKILL.md");
        if !path.is_file() {
            continue; // e.g. .DS_Store
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.split("---").nth(1).unwrap().lines() {
            let value = line.split_once(':').map_or("", |(_, v)| v.trim());
            assert!(
                !value.contains(": ") || value.starts_with(['"', '\'']),
                "{}: quote this value: {line}",
                path.display()
            );
        }
    }
}
