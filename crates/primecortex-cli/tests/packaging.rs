//! The Dockerfile lists every crate by hand for its dependency layer.
//! A missing one only fails in the slow image build.

#[test]
fn the_dockerfile_knows_every_crate() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dockerfile = std::fs::read_to_string(root.join("Dockerfile")).expect("Dockerfile");
    let stubs = dockerfile
        .lines()
        .find(|l| l.starts_with("RUN for crate in "))
        .expect("stub loop");
    for entry in std::fs::read_dir(root.join("crates")).expect("crates") {
        let path = entry.expect("entry").path();
        if !path.join("Cargo.toml").is_file() {
            continue;
        }
        let name = path.file_name().expect("name").to_string_lossy();
        let copy = format!("COPY crates/{name}/Cargo.toml crates/{name}/Cargo.toml");
        assert!(dockerfile.contains(&copy), "missing: {copy}");
        let listed = stubs.split([' ', ';']).any(|w| w == name);
        assert!(listed, "{name} has no stub in the Dockerfile");
    }
}
