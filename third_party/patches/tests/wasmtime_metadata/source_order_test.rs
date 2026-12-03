#[test]
fn wit_sources_and_interfaces_have_stable_order() {
    let root = std::path::PathBuf::from(std::env::var_os("TEST_TMPDIR").unwrap());
    let names: Vec<_> = (0..32).map(|i| format!("interface-{i:02}")).collect();
    for reverse in [false, true] {
        let dir = root.join(if reverse { "reverse" } else { "forward" });
        std::fs::create_dir(&dir).unwrap();
        let mut creation_order = names.clone();
        if reverse {
            creation_order.reverse();
        }
        for name in creation_order {
            std::fs::write(
                dir.join(format!("{name}.wit")),
                format!("package test:order; interface {name} {{ f: func(); }}"),
            )
            .unwrap();
        }
        let mut resolve = wit_parser::Resolve::default();
        let (pkg, sources) = resolve.push_dir(&dir).unwrap();
        let interfaces: Vec<_> = resolve.packages[pkg].interfaces.keys().cloned().collect();
        assert_eq!(interfaces, names);
        let files: Vec<_> = sources
            .paths()
            .map(|path| path.file_stem().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(files, names);
    }
}
