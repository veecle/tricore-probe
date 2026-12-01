use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr::NonNull,
};

use anyhow::Context;

use super::{registers::RegisterGroups, reset::ResetClass, MCD_LIB};

use crate::{
    breakpoint::TriggerType,
    error::expect_error,
    mcd_bindings::{
        mcd_core_con_info_st, mcd_core_event_et, mcd_core_st, mcd_core_state_et, mcd_core_state_st,
        mcd_trig_set_state_st, mcd_trig_simple_core_st, mcd_trig_state_st, mcd_txlist_st,
        MCD_CORE_EVENT_CHL_PENDING, MCD_CORE_EVENT_MEMORY_CHANGE, MCD_CORE_EVENT_REGISTER_CHANGE,
        MCD_CORE_EVENT_STOPPED, MCD_CORE_EVENT_TRACE_CHANGE, MCD_CORE_EVENT_TRIGGER_CHANGE,
        MCD_CORE_STATE_CUSTOM_HI, MCD_CORE_STATE_CUSTOM_LO, MCD_CORE_STATE_DEBUG,
        MCD_CORE_STATE_HALTED, MCD_CORE_STATE_RUNNING, MCD_CORE_STATE_UNKNOWN,
        MCD_CORE_STEP_TYPE_INSTR, TRUE,
    },
    transaction::{create_transaction, Type},
};

#[derive(Debug)]
pub struct Core<'a> {
    pub core: NonNull<mcd_core_st>,
    _core_connection: &'a mcd_core_con_info_st,
    payload_size: Cell<Option<u32>>,
    memory_regions: RefCell<Option<Vec<crate::memory::Region>>>,
    closed: bool,
}

impl<'a> Core<'a> {
    pub fn new(core: NonNull<mcd_core_st>, core_connection: &'a mcd_core_con_info_st) -> Self {
        Core {
            core,
            _core_connection: core_connection,
            payload_size: Cell::new(None),
            memory_regions: RefCell::new(None),
            closed: false,
        }
    }

    /// Closes once and reports cleanup errors. The handle is never reused after close.
    pub fn close(mut self) -> anyhow::Result<()> {
        self.close_inner()
    }
    fn close_inner(&mut self) -> anyhow::Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let rc = unsafe { MCD_LIB.mcd_close_core_f(self.core.as_ptr()) };
        anyhow::ensure!(rc == 0, "MCD core close failed: {rc}");
        Ok(())
    }

    pub fn reset(&self, reset_type: ResetClass, halt_after_reset: bool) -> anyhow::Result<()> {
        self.memory_regions.borrow_mut().take();
        let reset_vector = reset_type.as_vector();
        let rst_and_halt = if halt_after_reset { 1 } else { 0 };
        let result = unsafe { MCD_LIB.mcd_rst_f(self.core.as_ptr(), reset_vector, rst_and_halt) };
        if result != 0 {
            Err(expect_error(Some(self))).with_context(|| "Library reported an error")
        } else {
            Ok(())
        }
    }

    pub fn stop(&self, global: bool) -> anyhow::Result<()> {
        // Call mcd_stop_f with global set to false (0) to stop only this core
        let result = unsafe { MCD_LIB.mcd_stop_f(self.core.as_ptr(), global as u32) };
        if result != 0 {
            Err(expect_error(Some(self))).with_context(|| "Failed to stop core")
        } else {
            Ok(())
        }
    }

    pub fn get_reset_classes(&self) -> anyhow::Result<impl Iterator<Item = ResetClass<'_>>> {
        let mut reset_classes = 0;
        let result =
            unsafe { MCD_LIB.mcd_qry_rst_classes_f(self.core.as_ptr(), &mut reset_classes) };
        if result != 0 {
            return Err(expect_error(Some(self)))
                .with_context(|| "Could not obtain a list of available reset classes");
        }

        Ok((0..32)
            .filter(move |bit| (reset_classes & (1 << *bit)) != 0)
            .map(|bit_set| ResetClass::construct_reset_class(self, bit_set)))
    }

    /// Queries the state of the core.
    #[allow(clippy::result_large_err)]
    // The large result is due to the unboxed error string for the bindgen type.
    pub fn query_state(&self) -> Result<CoreInfo, crate::error::Error> {
        let mut output = mcd_core_state_st::default();
        let result = unsafe { MCD_LIB.mcd_qry_state_f(self.core.as_ptr(), &mut output) };

        if result != 0 {
            return Err(expect_error(Some(self)));
        }

        Ok(output.into())
    }

    /// Behaves like [Self::query_state], but it will never exit gracefully.
    pub fn query_state_gracefully(
        &self,
        mut should_query_again: impl FnMut(&crate::error::Error) -> bool,
    ) -> anyhow::Result<CoreInfo> {
        loop {
            match self.query_state() {
                Ok(info) => return Ok(info),
                Err(error) => {
                    if should_query_again(&error) {
                        continue;
                    }
                    return Err(error).context("Error is not tolerated");
                }
            }
        }
    }

    fn query_payload_size(&self) -> anyhow::Result<u32> {
        if let Some(payload) = self.payload_size.get() {
            return Ok(payload);
        }
        let mut payload = 0;
        let result =
            unsafe { MCD_LIB.mcd_qry_max_payload_size_f(self.core.as_ptr(), &mut payload) };
        if result != 0 {
            return Err(expect_error(Some(self))).context("Cannot query payload size");
        }
        anyhow::ensure!(payload > 0, "MCD returned a zero payload size");
        self.payload_size.set(Some(payload));
        Ok(payload)
    }

    pub(crate) fn transfer(
        &self,
        address: crate::mcd_bindings::mcd_addr_st,
        buffer: &mut [u8],
        kind: Type,
    ) -> anyhow::Result<()> {
        self.transfer_with_width(address, buffer, kind, Some(4))
    }

    fn transfer_with_width(
        &self,
        address: crate::mcd_bindings::mcd_addr_st,
        buffer: &mut [u8],
        kind: Type,
        width: Option<u8>,
    ) -> anyhow::Result<()> {
        if buffer.is_empty() {
            return Ok(());
        }
        address
            .address
            .checked_add((buffer.len() - 1) as u64)
            .context("Address range overflows")?;
        let payload = self.query_payload_size()? as usize;
        crate::transaction::transfer_chunks(
            address.address,
            buffer,
            payload,
            width,
            |offset, access_width, chunk| {
                let mut transaction =
                    create_transaction(address.address + offset as u64, kind, chunk);
                transaction.access_width = access_width;
                transaction.addr = address;
                transaction.addr.address += offset as u64;
                let mut list = mcd_txlist_st {
                    tx: &mut transaction,
                    num_tx: 1,
                    num_tx_ok: 0,
                };
                let result = unsafe { MCD_LIB.mcd_execute_txlist_f(self.core.as_ptr(), &mut list) };
                if result != 0 {
                    return Err(expect_error(Some(self))).context(
                        "Memory transaction failed; target may have been partially modified",
                    );
                }
                Ok((list.num_tx_ok, transaction.num_bytes_ok as usize))
            },
        )
    }

    pub fn memory_spaces(&self) -> anyhow::Result<Vec<crate::memory::Region>> {
        if self.memory_regions.borrow().is_none() {
            let regions = crate::memory::query_regions(self)?;
            *self.memory_regions.borrow_mut() = Some(regions);
        }
        Ok(self.memory_regions.borrow().as_ref().unwrap().clone())
    }

    fn memory_address(
        &self,
        address: u64,
        length: usize,
        space: Option<u32>,
    ) -> anyhow::Result<crate::mcd_bindings::mcd_addr_st> {
        let regions = self.memory_spaces()?;
        let region = crate::memory::resolve_region(&regions, address, length, space)?;
        Ok(crate::mcd_bindings::mcd_addr_st {
            address,
            mem_space_id: region.id,
            addr_space_id: 0,
            addr_space_type: 0,
        })
    }

    pub fn read_bytes(&self, address: u64, length: usize) -> anyhow::Result<Vec<u8>> {
        self.read_memory(address, length, None, None)
    }
    pub fn read_memory(
        &self,
        address: u64,
        length: usize,
        space: Option<u32>,
        width: Option<u8>,
    ) -> anyhow::Result<Vec<u8>> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let address = self.memory_address(address, length, space)?;
        let mut data = vec![0; length];
        self.transfer_with_width(address, &mut data, Type::Read, width)?;
        Ok(data)
    }

    /// Raw memory write; no flash algorithm or retry of incomplete transactions.
    pub fn write(&self, address: u64, data: Vec<u8>) -> anyhow::Result<()> {
        self.write_memory(address, data, None, None)
    }
    pub fn write_memory(
        &self,
        address: u64,
        mut data: Vec<u8>,
        space: Option<u32>,
        width: Option<u8>,
    ) -> anyhow::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let address = self.memory_address(address, data.len(), space)?;
        self.transfer_with_width(address, &mut data, Type::Write, width)
    }

    /// Activates the current trigger set, reporting driver errors.
    pub fn activate_triggers(&self) -> anyhow::Result<()> {
        let result = unsafe { MCD_LIB.mcd_activate_trig_set_f(self.core.as_ptr()) };
        if result != 0 {
            return Err(expect_error(Some(self))).context("Cannot activate triggers");
        }
        Ok(())
    }

    pub fn run(&self) -> anyhow::Result<()> {
        self.run_scoped(false)
    }

    pub fn run_scoped(&self, global: bool) -> anyhow::Result<()> {
        let result = unsafe { MCD_LIB.mcd_run_f(self.core.as_ptr(), global as u32) };
        if result != 0 {
            Err(expect_error(Some(self))).with_context(|| "Internal library reported an error")
        } else {
            Ok(())
        }
    }

    /// Query the actual vendor trigger model, not just our local handles.
    pub fn trigger_ids(&self) -> anyhow::Result<Vec<u32>> {
        let mut ids = vec![0; 64];
        let mut count = ids.len() as u32;
        let rc = unsafe {
            MCD_LIB.mcd_qry_trig_set_f(self.core.as_ptr(), 0, &mut count, ids.as_mut_ptr())
        };
        anyhow::ensure!(
            rc == 0,
            "Trigger enumeration failed: {}",
            expect_error(Some(self))
        );
        anyhow::ensure!(
            count <= ids.len() as u32,
            "Trigger enumeration exceeded capacity"
        );
        ids.truncate(count as usize);
        Ok(ids)
    }

    pub fn step(&self) -> anyhow::Result<()> {
        let step_type = MCD_CORE_STEP_TYPE_INSTR as u32;

        let result = unsafe { MCD_LIB.mcd_step_f(self.core.as_ptr(), 0, step_type, 1) };

        if result != 0 {
            Err(expect_error(Some(self))).with_context(|| "Internal library reported an error")
        } else {
            Ok(())
        }
    }

    pub fn create_breakpoint(
        &self,
        trigger_type: TriggerType,
        address: u64,
        size: u64,
    ) -> anyhow::Result<Trigger<'_>> {
        let mut trigger = mcd_trig_simple_core_st::create_trigger(trigger_type, address, size);
        let mut trigger_id = 0;

        let result = unsafe {
            MCD_LIB.mcd_create_trig_f(
                self.core.as_ptr(),
                &mut trigger as *mut mcd_trig_simple_core_st as *mut c_void,
                &mut trigger_id,
            )
        };

        if result != 0 {
            return Err(expect_error(Some(self))).with_context(|| "Library reported an error");
        }

        log::trace!("trigger is modified: {:?}", trigger.modified == TRUE);

        Ok(Trigger {
            core: self,
            trigger_id,
        })
    }

    pub fn create_hardware_breakpoint(
        &self,
        trigger_type: TriggerType,
        address: u64,
        size: u64,
    ) -> anyhow::Result<Trigger<'_>> {
        self.hardware_breakpoint(trigger_type, address, size, false)
    }

    /// Use the same address descriptor as the verified instruction read.
    pub fn create_exact_ip_breakpoint(&self, address: u64) -> anyhow::Result<Trigger<'_>> {
        self.hardware_breakpoint(TriggerType::IP, address, 1, true)
    }

    fn hardware_breakpoint(
        &self,
        trigger_type: TriggerType,
        address: u64,
        size: u64,
        exact_ip: bool,
    ) -> anyhow::Result<Trigger<'_>> {
        anyhow::ensure!(size > 0, "Hardware breakpoint size must be nonzero");
        let mut trigger =
            mcd_trig_simple_core_st::create_hardware_trigger(trigger_type, address, size);
        if exact_ip {
            trigger.addr_start = self.memory_address(address, 1, None)?;
        }
        let requested = (
            trigger.type_,
            trigger.option,
            trigger.action,
            trigger.addr_start.address,
            trigger.addr_start.mem_space_id,
            trigger.addr_range,
        );
        let mut trigger_id = 0;

        let result = unsafe {
            MCD_LIB.mcd_create_trig_f(
                self.core.as_ptr(),
                &mut trigger as *mut mcd_trig_simple_core_st as *mut c_void,
                &mut trigger_id,
            )
        };

        if result != 0 {
            return Err(expect_error(Some(self))).with_context(|| "Library reported an error");
        }

        log::trace!("trigger is modified: {:?}", trigger.modified == TRUE);

        let handle = Trigger {
            core: self,
            trigger_id,
        };
        if exact_ip
            && (trigger.modified != 0
                || requested
                    != (
                        trigger.type_,
                        trigger.option,
                        trigger.action,
                        trigger.addr_start.address,
                        trigger.addr_start.mem_space_id,
                        trigger.addr_range,
                    ))
        {
            if trigger_id == 0 {
                handle.remove_sole_trigger()
            } else {
                handle.remove()
            }
            .context("Modified instruction trigger could not be removed")?;
            anyhow::bail!("Driver changed the requested instruction breakpoint");
        }
        Ok(handle)
    }

    pub fn download_triggers(&self) {
        let _state = self.sample_triggers();

        let result = unsafe { MCD_LIB.mcd_activate_trig_set_f(self.core.as_ptr()) };

        assert_eq!(result, 0);
    }

    pub fn sample_triggers(&self) -> TriggerSetState {
        let mut state = mcd_trig_set_state_st::default();

        let result = unsafe { MCD_LIB.mcd_qry_trig_set_state_f(self.core.as_ptr(), &mut state) };
        assert_eq!(result, 0);

        state.into()
    }

    pub fn register_groups(&self) -> anyhow::Result<RegisterGroups<'_>> {
        RegisterGroups::from_core(self)
    }
}

#[derive(Debug)]
pub struct TriggerSetState {
    pub is_active: bool,
}

impl From<mcd_trig_set_state_st> for TriggerSetState {
    fn from(value: mcd_trig_set_state_st) -> Self {
        TriggerSetState {
            is_active: value.active == TRUE,
        }
    }
}

#[derive(Debug)]
pub struct TriggerState {
    pub active: bool,
    pub captured: Option<bool>,
    pub trigger_count: Option<u64>,
}

impl From<mcd_trig_state_st> for TriggerState {
    fn from(value: mcd_trig_state_st) -> Self {
        let captured = if value.captured_valid == 0 {
            None
        } else {
            Some(value.captured != 0)
        };
        let trigger_count = if value.count_valid == 0 {
            None
        } else {
            Some(value.count_value)
        };
        TriggerState {
            active: value.active != 0,
            captured,
            trigger_count,
        }
    }
}

pub struct Trigger<'a> {
    core: &'a Core<'a>,
    trigger_id: u32,
}

impl Trigger<'_> {
    pub fn id(&self) -> u32 {
        self.trigger_id
    }
    /// DAS can assign ID zero. Its set-removal fallback is valid only for a
    /// verified singleton set owned by this handle.
    pub fn remove_sole_trigger(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.core.trigger_ids()? == [self.trigger_id],
            "Trigger ownership changed"
        );
        if self.trigger_id != 0 {
            return self.remove();
        }
        let rc = unsafe { MCD_LIB.mcd_remove_trig_set_f(self.core.core.as_ptr()) };
        if rc != 0 {
            return Err(expect_error(Some(self.core))).context("Cannot remove sole trigger");
        }
        Ok(())
    }
    pub fn get_state(&self) -> anyhow::Result<TriggerState> {
        let mut state_output = mcd_trig_state_st::default();
        let result = unsafe {
            MCD_LIB.mcd_qry_trig_state_f(
                self.core.core.as_ptr(),
                self.trigger_id,
                &mut state_output,
            )
        };
        if result != 0 {
            return Err(expect_error(Some(self.core)))
                .with_context(|| "Cannot query state for trigger");
        }
        assert_eq!(result, 0);

        Ok(state_output.into())
    }

    pub fn remove(&self) -> anyhow::Result<()> {
        let result = unsafe { MCD_LIB.mcd_remove_trig_f(self.core.core.as_ptr(), self.trigger_id) };
        if result != 0 {
            return Err(expect_error(Some(self.core))).with_context(|| "Cannot remove trigger");
        }

        Ok(())
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct CoreInfo {
    pub state: CoreState,
    pub events: CoreEvents,
    pub hw_thread_id: u32,
    pub trigger_id: u32,
    pub stop_reason: String,
    pub info: String,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct CoreEvents {
    pub memory_change: bool,
    pub register_changed: bool,
    pub trace_changed: bool,
    pub trigger_changed: bool,
    pub stopped: bool,
    pub chl_pending: bool,
}

impl From<mcd_core_event_et> for CoreEvents {
    fn from(value: mcd_core_event_et) -> Self {
        let value = value as i32;
        CoreEvents {
            memory_change: (value & MCD_CORE_EVENT_MEMORY_CHANGE) != 0,
            register_changed: (value & MCD_CORE_EVENT_REGISTER_CHANGE) != 0,
            trace_changed: (value & MCD_CORE_EVENT_TRACE_CHANGE) != 0,
            trigger_changed: (value & MCD_CORE_EVENT_TRIGGER_CHANGE) != 0,
            stopped: (value & MCD_CORE_EVENT_STOPPED) != 0,
            chl_pending: (value & MCD_CORE_EVENT_CHL_PENDING) != 0,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum CoreState {
    Unknown,
    Running,
    Halted,
    Debug,
    Custom,
}

impl From<mcd_core_state_et> for CoreState {
    fn from(value: mcd_core_state_et) -> Self {
        let value = value as i32;
        match value {
            _ if value == MCD_CORE_STATE_UNKNOWN => Self::Unknown,
            _ if value == MCD_CORE_STATE_RUNNING => Self::Running,
            _ if value == MCD_CORE_STATE_HALTED => Self::Halted,
            _ if value == MCD_CORE_STATE_DEBUG => Self::Debug,
            _ if (MCD_CORE_STATE_CUSTOM_LO..MCD_CORE_STATE_CUSTOM_HI).contains(&value) => {
                Self::Custom
            }
            _ => panic!("Invalid state {value}"),
        }
    }
}

impl From<mcd_core_state_st> for CoreInfo {
    fn from(value: mcd_core_state_st) -> Self {
        let stop_bytes: Vec<u8> = value
            .stop_str
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        let info_bytes: Vec<u8> = value
            .info_str
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        let stop_reason = String::from_utf8_lossy(&stop_bytes).into_owned();
        let info = String::from_utf8_lossy(&info_bytes).into_owned();
        CoreInfo {
            state: value.state.into(),
            events: value.event.into(),
            hw_thread_id: value.hw_thread_id,
            trigger_id: value.trig_id,
            stop_reason,
            info,
        }
    }
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.close_inner() {
            log::warn!("{error:#}");
        }
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn preserves_stop_details_with_bounded_vendor_text() {
        let mut raw = mcd_core_state_st {
            state: MCD_CORE_STATE_DEBUG as u32,
            trig_id: 42,
            hw_thread_id: 1,
            event: MCD_CORE_EVENT_STOPPED as u32,
            ..Default::default()
        };
        raw.stop_str[0] = b'B' as _;
        raw.info_str.fill(-1);
        let state = CoreInfo::from(raw);
        assert_eq!(state.state, CoreState::Debug);
        assert_eq!(state.trigger_id, 42);
        assert_eq!(state.hw_thread_id, 1);
        assert!(state.events.stopped);
        assert_eq!(state.stop_reason, "B");
        assert!(state.info.contains('\u{fffd}'));
    }
}
