use std::path::Path;

use anyhow::Result;
use hyperlight_js::{SandboxBuilder, Script};

fn main() -> Result<()> {
    const PORT: u16 = 8888;
    let mut sandbox = SandboxBuilder::new()
        .with_debugger_port(PORT)
        .build()?
        .load_runtime()?;
    sandbox.enable_debugger(true)?;
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/javascript_debugger/handler.js");
    sandbox.add_handler("handler", Script::from_file(source)?)?;

    println!("Attach the JavaScript debugger on localhost:{PORT}, then continue.");
    let mut sandbox = sandbox.get_loaded_sandbox()?;
    let result = sandbox.handle_event("handler", r#"{"n":15}"#.into(), None)?;
    println!("{result}");
    Ok(())
}
