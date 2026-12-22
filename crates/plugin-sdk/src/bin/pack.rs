use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::PathBuf;
use wit_component::ComponentEncoder;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [input, output] = args.as_slice() else {
        bail!("usage: pagermaid-plugin-pack <guest-module.wasm> <package/plugin.wasm>");
    };
    let input = PathBuf::from(input);
    let output = PathBuf::from(output);
    let module = std::fs::read(&input).with_context(|| format!("read {}", input.display()))?;
    let component = ComponentEncoder::default()
        .validate(true)
        .module(&module)?
        .encode()
        .context("encode component from a guest module containing WIT metadata")?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".pagermaid-pack-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Publish a regular package file subject to umask. Preserve a private
        // package's permissions when rebuilding it.
        let mode = match output.metadata() {
            Ok(existing) => existing.permissions().mode() & 0o666,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0o666,
            Err(error) => return Err(error.into()),
        };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    let mut tmp = builder.tempfile_in(parent)?;
    tmp.write_all(&component)?;
    tmp.persist(&output)
        .with_context(|| format!("write {}", output.display()))?;
    Ok(())
}
