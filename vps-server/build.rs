use std::path::Path;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(admin_web)");
    println!("cargo:rerun-if-env-changed=NOVEL_CORE_REQUIRE_WEB");
    println!("cargo:rerun-if-changed=web/dist");
    let dist = Path::new("web/dist");
    let ready = [
        "index.html",
        "app.css",
        "app.js",
        "manifest.webmanifest",
        "sw.js",
        "icon-192.png",
        "icon-512.png",
    ]
    .iter()
    .all(|name| {
        dist.join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    });
    if ready {
        println!("cargo:rustc-cfg=admin_web");
    } else if std::env::var_os("NOVEL_CORE_REQUIRE_WEB").is_some() {
        panic!("missing admin assets: run npm ci && npm run build in vps-server/web");
    }
}
