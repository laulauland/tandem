use std::env;
use std::path::PathBuf;

use anyhow::{bail, Result};
use jj_tandem_server::site::{export_static_site, DEFAULT_DISPLAY_URL};

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.len() > 2 {
        bail!("usage: export_site <out-dir> [public-url]");
    }
    let out_dir = PathBuf::from(&args[0]);
    let public_url = args
        .get(1)
        .map(String::as_str)
        .unwrap_or(DEFAULT_DISPLAY_URL);
    export_static_site(&out_dir, public_url)?;
    println!(
        "exported static site to {} ({public_url})",
        out_dir.display()
    );
    Ok(())
}
