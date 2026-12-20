//! The same CLI the standalone `mcp-register` crate builds, shipped as a bin of
//! this crate too so the integration tests (which drive it against the real
//! broker and server) can reach it via `CARGO_BIN_EXE_mcp-register`.

fn main() -> anyhow::Result<()> {
    mcp_register::cli::main()
}
