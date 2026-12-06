use anyhow::bail;
use std::fs::File;
use std::mem;
use std::os::fd::AsRawFd;
use tracing::{error, info, instrument, warn};

pub struct ComputeNsHandle<'a> {
    handle: super::NsHandle<'a>,
}

impl ComputeNsHandle<'_> {
    pub fn try_get_owned(&self) -> anyhow::Result<OwnedComputeNsHandle> {
        Ok(OwnedComputeNsHandle {
            file: self.handle.ctl.file.try_clone()?,
            nsid: self.handle.nsid,
        })
    }
}

impl<'a> From<super::NsHandle<'a>> for ComputeNsHandle<'a> {
    fn from(handle: super::NsHandle<'a>) -> Self {
        Self { handle }
    }
}

pub struct OwnedComputeNsHandle {
    file: File,
    nsid: u32,
}

impl OwnedComputeNsHandle {
    /// Sends a command to execute the requested program.
    ///
    /// Returns the status of the program.
    #[instrument(skip(self, mem_ranges))]
    pub fn execute_command(
        &self,
        pmid: u16,
        mem_ranges: &[MemRange],
        cparm: [u64; 2],
    ) -> anyhow::Result<u64> {
        let cdw3 = match mem_ranges.len() {
            0 => bail!("At least one memory range must be given"),
            v @ 1..128 => v as u32,
            128.. => bail!("Too many memory ranges, must be less than 128"),
        };

        let mut cmd_data_buffer = Vec::with_capacity(mem_ranges.len() * size_of::<MemRange>());
        for i in mem_ranges {
            cmd_data_buffer.extend_from_slice(i.as_bytes());
        }

        let cmd = super::NvmeCmd {
            opcode: 1,
            flags: 0,
            rsvd1: 0,
            nsid: self.nsid,
            cdw2: pmid as u32,
            cdw3,
            metadata: 0,
            addr: 0,
            metadata_len: 0,
            data_len: 0,
            cdw10: cparm[0] as u32,
            cdw11: (cparm[0] >> 32) as u32,
            cdw12: cparm[1] as u32,
            cdw13: (cparm[1] >> 32) as u32,
            cdw14: 0,
            cdw15: 0,
            timeout_ms: u32::MAX,
            result: 0,
            phantom: Default::default(),
        };
        let Ok(mut cmd) = cmd.attach_data(&cmd_data_buffer) else {
            unreachable!()
        };

        info!("Sending execute command");
        super::send_io_command(&self.file, &mut cmd)
            .inspect_err(|e| error!("Command completed with {e}"))?;
        warn!("IOCTL truncated result to 32 bits");
        Ok(cmd.result as u64)
    }

    pub fn activate_program(&mut self, pnid: u16, active: bool) -> anyhow::Result<()> {
        let mut cmd = super::NvmeCmd {
            opcode: 0x88,
            flags: 0,
            rsvd1: 0,
            nsid: self.nsid,
            cdw2: 0,
            cdw3: 0,
            metadata: 0,
            addr: 0,
            metadata_len: 0,
            data_len: 0,
            cdw10: pnid as u32 | ((active as u32) << 16),
            cdw11: 0,
            cdw12: 0,
            cdw13: 0,
            cdw14: 0,
            cdw15: 0,
            timeout_ms: 0,
            result: 0,
            phantom: Default::default(),
        };

        info!("Attempting to activate program {pnid} {active}");
        match unsafe { super::nvme_admin_cmd(self.file.as_raw_fd(), &mut cmd) } {
            Ok(0) => {
                info!("Success");
                Ok(())
            }
            Ok(0x8e) => bail!("Invalid pro gram data"),
            Ok(0x8c) => bail!("Invalid program index"),
            Ok(0x93) => bail!("Maximum number of programs already activated"),
            Ok(0x96) => bail!("No program associated with this index"),
            Ok(0x99) => bail!("Program in use"),
            // SAFETY: This is safe
            Ok(e) => Err(nix::errno::Errno::from_raw(unsafe {
                error!("Raw error {e:#x}");
                libnvme_sys::nvme_status_to_errno(e, false)
            } as i32))?,
            Err(e) => Err(e)?,
        }
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct MemRange {
    nsid: u32,
    len: u32,
    offset: u64,
    reserved: [u8; 16],
}

impl MemRange {
    pub fn new(nsid: u32, offset: u64, len: u32) -> Self {
        MemRange {
            nsid,
            len,
            offset,
            reserved: [0; _],
        }
    }

    /// Expects a string describing the memory region.
    /// The string has the format "namespace->start_byte..+len"
    pub fn from_str(cfg: &str) -> anyhow::Result<Self> {
        let mut split_ns = cfg.split("->");
        let Some(ns_raw) = split_ns.next() else {
            bail!("expected string")
        };
        let Some(range) = split_ns.next() else {
            bail!("expected '->' token")
        };
        let None = split_ns.next() else {
            bail!("Expected only one '->' token")
        };

        let mut range_split = range.split("..+");
        let Some(start_pos) = range_split.next() else {
            bail!("Expected a range argument")
        };
        let Some(len) = range_split.next() else {
            bail!("expected a length argument")
        };

        let nsid = from_auto_radx(ns_raw)
            .map_err(|_| anyhow::anyhow!("expected integer, got {ns_raw}"))?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Overflow while parsing namespace ID"))?;

        let start_pos = from_auto_radx(start_pos)
            .map_err(|_| anyhow::anyhow!("expected integer, got {start_pos}"))?;

        let len = from_auto_radx(len)
            .map_err(|_| anyhow::anyhow!("expected integer, got {len}"))?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Overflow while parsing len"))?;

        Ok(Self::new(nsid, start_pos, len))
    }

    fn as_bytes(&self) -> &[u8; size_of::<Self>()] {
        unsafe { mem::transmute(self) }
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn size(&self) -> u32 {
        self.len
    }

    pub fn namespace(&self) -> u32 {
        self.nsid
    }
}

fn from_auto_radx(s: &str) -> anyhow::Result<u64, std::num::ParseIntError> {
    let (radx, prefix_len) = if s.len() < 2 {
        (10, 0)
    } else {
        let Ok(prefix): Result<[u8; 2], _> = s.as_bytes()[0..2].try_into() else {
            unreachable!()
        };
        let prefix = [prefix[0] as char, prefix[1] as char];

        match prefix {
            ['0', 'o'] => (8, 2),
            ['0', 'd'] => (10, 2),
            ['0', 'b'] => (2, 2),
            ['0', 'x'] => (16, 2),
            ['0', _] => (8, 1),
            _ => (10, 0),
        }
    };

    u64::from_str_radix(s.split_at(prefix_len).1, radx)
}
