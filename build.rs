//! Explorer reads an executable's icon and name from a resource inside it.
//! macOS and Linux attach the same mark outside the binary — an `.icns` in the
//! bundle, PNGs beside the desktop entry — so this runs only when the binary
//! itself is what Windows will show.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(remote_drivers)");
    println!("cargo:rustc-check-cfg=cfg(driver_worker)");
    let drivers = [
        "ORACLE",
        "DATABRICKS",
        "REDIS",
        "MONGODB",
        "TURSO",
        "CLICKHOUSE",
        "SNOWFLAKE",
    ];
    let linked = drivers
        .iter()
        .filter(|name| std::env::var_os(format!("CARGO_FEATURE_NATIVE_{name}")).is_some())
        .count();
    let worker = std::env::var_os("CARGO_FEATURE_DRIVER_WORKER").is_some();
    let desktop = std::env::var_os("CARGO_FEATURE_DESKTOP").is_some();
    assert!(
        desktop || worker,
        "Use --no-default-features --features desktop for a packaged app"
    );
    if linked < drivers.len() {
        println!("cargo:rustc-cfg=remote_drivers");
        if worker {
            assert!(!desktop, "Workers must omit the desktop feature");
            assert_eq!(
                linked, 1,
                "A driver worker requires exactly one native driver feature"
            );
            println!("cargo:rustc-cfg=driver_worker");
        }
    }
    println!("cargo:rerun-if-env-changed=DBDELVE_CHANNEL");
    println!("cargo:rerun-if-env-changed=DBDELVE_VERSION");

    #[cfg(target_os = "windows")]
    {
        let (icon, name) = match std::env::var("DBDELVE_CHANNEL").as_deref() {
            Ok("nightly") => ("assets/windows/dbdelve-nightly.ico", "DBDelve Nightly"),
            _ => ("assets/windows/dbdelve.ico", "DBDelve"),
        };
        println!("cargo:rerun-if-changed={icon}");
        let mut resource = winresource::WindowsResource::new();
        // Open With names an app by these, not by its ProgID's FriendlyAppName;
        // left to Cargo's package name, both channels were listed as "dbdelve".
        resource
            .set_icon(icon)
            .set("ProductName", name)
            .set("FileDescription", name);
        resource
            .compile()
            .unwrap_or_else(|error| panic!("could not embed the Windows icon: {error}"));
    }
}
