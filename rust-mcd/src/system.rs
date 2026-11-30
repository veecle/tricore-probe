//! Abstracts over a system connected to a server
//!
//! TODO This also abstracts over connecting to a server. This concept should be
//! split into a separate module/structure.

use anyhow::bail;

use crate::{
    config::ServerConfig, connection::ServerInfo, error::McdError,
    mcd_bindings::mcd_core_con_info_st, raw::McdReturnError, MCD_LIB,
};

use super::core::Core;

/// This structure represents a System-on-Chip (SoC).
pub struct System {
    core_connection: Vec<mcd_core_con_info_st>,
    server: *mut crate::mcd_bindings::mcd_server_st,
    closed: bool,
}

impl System {
    fn open(server_information: &ServerInfo) -> anyhow::Result<Self> {
        let mut system = Self {
            core_connection: Vec::new(),
            server: std::ptr::null_mut(),
            closed: false,
        };
        let configuration = ServerConfig {
            acc_hw: Some(server_information.acc_hw().to_owned()),
        }
        .as_config_string();
        system.server = MCD_LIB
            .open_server(configuration.as_c_str())
            .add_mcd_error_info(None)?;
        Ok(system)
    }

    pub(crate) fn connect(server_information: &ServerInfo) -> anyhow::Result<Self> {
        Self::connect_selected(server_information, None, None)
    }

    pub(crate) fn connect_selected(
        server_information: &ServerInfo,
        system_index: Option<usize>,
        device_index: Option<usize>,
    ) -> anyhow::Result<Self> {
        let mut system = Self::open(server_information)?;
        let systems = crate::discovery::systems()?;
        let si = crate::discovery::select_index(systems.len(), system_index, "system")?;
        let devices = crate::discovery::devices(&systems[si])?;
        let di = crate::discovery::select_index(devices.len(), device_index, "device")?;
        system.core_connection = crate::discovery::cores(&devices[di])?;
        anyhow::ensure!(
            !system.core_connection.is_empty(),
            "Selected device exposes no cores"
        );
        Ok(system)
    }

    pub(crate) fn discover(
        server_information: &ServerInfo,
    ) -> anyhow::Result<Vec<crate::discovery::TargetInfo>> {
        let server = Self::open(server_information)?;
        let mut targets = Vec::new();
        for (si, system) in crate::discovery::systems()?.iter().enumerate() {
            for (di, device) in crate::discovery::devices(system)?.iter().enumerate() {
                let cores = crate::discovery::cores(device)?;
                targets.push(crate::discovery::TargetInfo {
                    system_index: si,
                    device_index: di,
                    system: crate::discovery::name(&system.system),
                    device: crate::discovery::name(&device.device),
                    cores: cores
                        .iter()
                        .map(|c| crate::discovery::name(&c.core))
                        .collect(),
                });
            }
        }
        server.close()?;
        Ok(targets)
    }

    /// Closes the server and exits MCD after all borrowed cores have been closed.
    pub fn close(mut self) -> anyhow::Result<()> {
        self.close_inner()
    }
    fn close_inner(&mut self) -> anyhow::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let rc = unsafe {
            let rc = if self.server.is_null() {
                0
            } else {
                MCD_LIB.mcd_close_server_f(self.server)
            };
            MCD_LIB.mcd_exit_f();
            rc
        };
        anyhow::ensure!(rc == 0, "MCD server close failed: {rc}");
        Ok(())
    }

    /// Opens a connection to a core of this system.
    ///
    /// Returns an error if the core index is out of range.
    pub fn get_core(&self, core_index: usize) -> Result<Core<'_>, anyhow::Error> {
        // I observed that in certain circumstances opening a core can fail (mcd_open_core_f
        // returns 2), so we retry as suggested by the MCD library documentation
        const TRIES: usize = 5;

        anyhow::ensure!(core_index < self.core_count(), "Invalid core index");
        for _ in 0..TRIES {
            match MCD_LIB.open_core(&self.core_connection[core_index]) {
                Ok(result) => return Ok(Core::new(result, &self.core_connection[core_index])),
                Err(McdReturnError::TryAgain) => continue,
                Err(other) => return Err(other).add_mcd_error_info(None),
            };
        }
        bail!("Could not open core after {TRIES} tries");
    }

    /// Returns the number of cores available in this this system.
    pub fn core_count(&self) -> usize {
        self.core_connection.len()
    }
}

impl Drop for System {
    fn drop(&mut self) {
        if let Err(error) = self.close_inner() {
            log::warn!("{error:#}");
        }
    }
}
