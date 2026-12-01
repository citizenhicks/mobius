pub fn export() -> String {
    "MotionTransform".into()
}

pub fn shader(input: &std::path::Path) -> String {
    const PATCH: &str = "src/fast/motion.patch";
    let upstream = std::fs::read(input).expect("read the upstream Metal shader");
    let hash = upstream
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    assert_eq!(
        hash, 0x281b122f2d8b77a3,
        "upstream shader changed; reconcile {PATCH}"
    );
    let result = std::process::Command::new("/usr/bin/patch")
        .args(["-s", "-f", "-F", "0", "-r", "/dev/null", "-o", "-"])
        .arg(input)
        .arg(PATCH)
        .output()
        .expect("run the system patch tool for the Metal shader");
    assert!(
        result.status.success(),
        "could not apply {PATCH}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).expect("the Metal shader is UTF-8")
}
