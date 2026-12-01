use refract_native::{list_projects, versions::snapshot_project};
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(env::var("GITHUB_ACTIONS")?.as_str(), "true");
    assert_eq!(env::var("RUNNER_ENVIRONMENT")?.as_str(), "github-hosted");

    let directory = PathBuf::from(env::args_os().nth(1).expect("pass the fixture project"));
    assert!(directory.is_absolute());
    let projects = directory.parent().expect("fixture projects directory");
    let project = list_projects(projects)?
        .into_iter()
        .find(|project| directory.file_name() == Some(std::ffi::OsStr::new(&project.id)))
        .expect("fixture project");
    assert_eq!(project.name, "Spectral methods for fluid dynamics");

    let source_file = directory.join("main.tex");
    let source = fs::read_to_string(&source_file)?;
    let previous_source = source.replace("Introduction", "Background and scope");
    assert_ne!(source, previous_source);
    fs::write(&source_file, previous_source)?;
    let previous = snapshot_project(projects, &project);
    fs::write(source_file, source)?;
    let previous = previous?;
    let current = snapshot_project(projects, &project)?;
    assert_ne!(previous.id, current.id);
    let versions = directory.join(".refract-versions");
    for (version, created) in [
        (previous, "2025-12-31T12:00:00.000Z"),
        (current, "2026-01-01T12:00:00.000Z"),
    ] {
        let manifest = versions.join(format!("{}.json", version.id));
        let mut data = serde_json::to_value(version)?;
        data["created"] = created.into();
        fs::write(manifest, serde_json::to_vec(&data)?)?;
    }
    Ok(())
}
