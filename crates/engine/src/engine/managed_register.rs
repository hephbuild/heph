//! Engine-side wiring for managed drivers. It is in the engine, not in
//! `heph-driver-support`, because it reads engine state (the FUSE runtime) and
//! supplies the default shell fallback built from `pluginexec`. The
//! driver-support crate must not depend on `pluginexec`.

use crate::engine::Engine;
use hdriver_bridge::{FuseSlot, ManagedDriverBridge};
use hdriver_support::driver_managed::ManagedDriver;

impl Engine {
    pub fn new_managed_driver(&self, driver: Box<dyn ManagedDriver>) -> ManagedDriverBridge {
        let fuse = self.fuse.layered_fs().map(|fs| FuseSlot {
            home: self.home.to_path_buf(),
            fs,
            fuse_lower: self.fuse.lower.clone(),
            fuse_upper: self.fuse.upper.clone(),
        });
        ManagedDriverBridge::new(
            driver,
            hplugin_exec::pluginexec::Driver::default_exec_shell_fallback(self.cfg.ca_vars.clone()),
            self.cfg.fuse.mode(),
            self.home.to_path_buf(),
            fuse,
        )
    }
}
