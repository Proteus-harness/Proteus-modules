#[cfg(all(unix, feature = "private-conversation"))]
fn main() -> anyhow::Result<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
    let [source, destination] = args.as_slice() else {
        anyhow::bail!("expected SESSION_DIR NEW_SQLITE_FILE")
    };
    let report = session_storage::export_repacked(source, destination)?;
    println!("{report:?}");
    Ok(())
}
#[cfg(not(all(unix, feature = "private-conversation")))]
fn main() {
    panic!("build on Unix with --features private-conversation")
}
