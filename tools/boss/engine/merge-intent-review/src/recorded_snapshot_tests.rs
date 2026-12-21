use super::*;

#[test]
fn recorded_main_ranges_reproduce_zero_count_recovery_failure() {
    for recorded in [
        include_str!("fixtures/main-compare-5273.json"),
        include_str!("fixtures/main-compare-5271.json"),
    ] {
        let value: Value = serde_json::from_str(recorded).unwrap();
        let diff = value["recorded_diff"].as_str().unwrap();
        // The entire recorded diff parses, including nested .patch content.
        let parsed = diff_text::parse_unified_diff(diff).unwrap();
        for section in parsed.values().filter_map(|file| file.patch.as_deref()) {
            boss_engine_unified_patch::normalize(section, None).unwrap();
        }
        assert_eq!(
            source::parse_diff_with_unified(&value, "head", diff).unwrap_err(),
            SourceError::Incomplete("invalid or truncated unified patch".into())
        );
        let path = value["reproducer_path"].as_str().unwrap();
        let file = value["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["filename"] == path)
            .unwrap();
        assert!(file.get("patch").is_none());
        assert_eq!(
            (file["additions"].as_u64(), file["deletions"].as_u64()),
            (Some(0), Some(0))
        );
        assert!(parsed[path].patch.as_ref().unwrap().contains('+'));
        let paths = value["files"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|file| [file["filename"].as_str(), file["previous_filename"].as_str()])
            .flatten()
            .collect();
        let main = workspace_snapshot::parse_snapshot(diff, "base", "head", &paths).unwrap();
        assert!(
            main.files
                .iter()
                .any(|file| file.path == path && file.patch.contains('+'))
        );
        assert!(
            main.files
                .iter()
                .any(|file| file.previous_path.is_some() && file.evidence.pure_rename_verified)
        );
        assert!(
            main.files
                .iter()
                .any(|file| file.path.ends_with(".patch") && file.patch.contains("+diff --git"))
        );
    }
}
