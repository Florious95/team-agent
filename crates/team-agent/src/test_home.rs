//! Scoped HOME for registry-writing unit tests. Use `#[serial_test::serial(env)]`.
#![allow(clippy::unwrap_used)]

pub(crate) struct IsolatedHome {
    prev: Option<std::ffi::OsString>,
    dir: std::path::PathBuf,
}

impl IsolatedHome {
    pub(crate) fn enter(tag: &str) -> Self {
        let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "ta-cli-home-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".team-agent").join("leaders")).unwrap();
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", &dir);
        Self { prev, dir }
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        match &self.prev {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
