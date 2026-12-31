use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

const TEMPLATE: &str = r#"#!/bin/sh
# @VERSION@
read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
eid=$(printf '%s' "$line" | sed -n 's/.*"effect_id":"\([^"]*\)".*/\1/p')
case "$line" in
  *'"method":"plugin.hello"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"protocol":1,"name":"fake","version":"0.1","seams":{"host":{"harnesses":["*"],"idempotent_effects":true},"link":{"harnesses":["*"],"idempotent_effects":true},"workspace":{"harnesses":["*"],"idempotent_effects":true}}}}\n' "$id" ;;
@ARMS@
  *)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id" ;;
esac
"#;

/// A fake plugin that answers `plugin.hello` and `arms`; `version` only changes its digest.
pub fn script(arms: &str, version: &str) -> String {
    TEMPLATE
        .replace("@ARMS@", arms)
        .replace("@VERSION@", version)
}

/// Create `path`, which must not exist, with exactly `mode` regardless of the umask.
pub fn create_exe(path: &Path, content: &str, mode: u32) {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}
