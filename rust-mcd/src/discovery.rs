//! Target enumeration shared by connection selection and inspection tools.
use crate::{error::McdError, mcd_bindings::mcd_core_con_info_st, raw::McdReturnError, MCD_LIB};
use anyhow::{ensure, Context};

#[derive(Debug)]
pub struct TargetInfo {
    pub system_index: usize,
    pub device_index: usize,
    pub system: String,
    pub device: String,
    pub cores: Vec<String>,
}

pub(crate) fn name(value: &[i8]) -> String {
    String::from_utf8_lossy(
        &value
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect::<Vec<_>>(),
    )
    .into_owned()
}

pub(crate) fn devices(system: &mcd_core_con_info_st) -> anyhow::Result<Vec<mcd_core_con_info_st>> {
    let mut count = 0;
    McdReturnError::from_library_call(unsafe {
        MCD_LIB.mcd_qry_devices_f(system, 0, &mut count, std::ptr::null_mut())
    })
    .add_mcd_error_info(None)?;
    ensure!(count <= 4096, "Unreasonable device count from MCD");
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut devices = vec![mcd_core_con_info_st::default(); count as usize];
    McdReturnError::from_library_call(unsafe {
        MCD_LIB.mcd_qry_devices_f(system, 0, &mut count, devices.as_mut_ptr())
    })
    .add_mcd_error_info(None)?;
    ensure!(
        count as usize <= devices.len(),
        "Device enumeration changed during query"
    );
    devices.truncate(count as usize);
    Ok(devices)
}

pub(crate) fn cores(device: &mcd_core_con_info_st) -> anyhow::Result<Vec<mcd_core_con_info_st>> {
    let count = MCD_LIB.query_core_count(device).add_mcd_error_info(None)?;
    ensure!(count <= 4096, "Unreasonable core count from MCD");
    if count == 0 {
        return Ok(Vec::new());
    }
    MCD_LIB
        .query_core_info(device, 0, count)
        .add_mcd_error_info(None)
}

pub(crate) fn systems() -> anyhow::Result<Vec<mcd_core_con_info_st>> {
    let count = MCD_LIB.query_system_count().add_mcd_error_info(None)?;
    ensure!(count <= 4096, "Unreasonable system count from MCD");
    if count == 0 {
        return Ok(Vec::new());
    }
    MCD_LIB.query_systems(count).add_mcd_error_info(None)
}

pub(crate) fn select_index(
    count: usize,
    requested: Option<usize>,
    label: &str,
) -> anyhow::Result<usize> {
    let index = match requested {
        Some(index) => index,
        None if count == 1 => 0,
        None => anyhow::bail!("Expected one {label}, found {count}; select an explicit index"),
    };
    (index < count)
        .then_some(index)
        .with_context(|| format!("{label} index {index} out of range (count {count})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_rejects_missing_ambiguous_and_invalid_targets() {
        assert!(select_index(0, None, "device").is_err());
        assert!(select_index(2, None, "device").is_err());
        assert!(select_index(1, Some(1), "device").is_err());
        assert_eq!(select_index(2, Some(1), "device").unwrap(), 1);
        assert_eq!(select_index(1, None, "device").unwrap(), 0);
    }
}
