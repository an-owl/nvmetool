use crate::nvme::{CommandSet, NsHandle};
use anyhow::ensure;
use std::os::fd::AsRawFd;

pub struct MemNsHandle<'a> {
    ns_handle: NsHandle<'a>,
}

impl MemNsHandle<'_> {
    pub fn read(&self, pos: u64, len: u32) -> anyhow::Result<Box<[u8]>> {
        ensure!((pos as u32 | len) & 0b11 != 0, "data must be aligned to 4");

        let buff = vec![0; len as usize].into_boxed_slice();
        let mut cmd = super::NvmeCmd::mem_at(self.ns_handle.nsid, SlmOpcode::Read, pos, len);
        cmd.attach_data(buff)
            .expect("Data should not already be attached");
        let status = unsafe { super::nvme_io_cmd(self.ns_handle.ctl.file.as_raw_fd(), &mut cmd) }?;
        ensure!(status == 0, "Command completed with status {}", status);
        Ok(cmd.get_data().expect("Data vanished"))
    }

    pub fn write(&self, pos: u64, buf: Box<[u8]>) -> anyhow::Result<()> {
        ensure!(
            (pos as usize | buf.len()) & 0b11 != 0,
            "data must be aligned to 4"
        );

        let mut cmd = super::NvmeCmd::mem_at(
            self.ns_handle.nsid,
            SlmOpcode::Write,
            pos,
            buf.len().try_into()?,
        );
        cmd.attach_data(buf)
            .expect("Data should not already be attached");

        super::send_io_command(&self.ns_handle.ctl.file, &mut cmd)?;

        Ok(())
    }

    pub fn fill(&self, pos: u64, len: u32) -> anyhow::Result<()> {
        ensure!((pos as u32 | len) & 0b11 != 0, "data must be aligned to 4");

        let mut cmd = super::NvmeCmd::mem_at(self.ns_handle.nsid, SlmOpcode::Fill, pos, len);

        let status = unsafe { super::nvme_io_cmd(self.ns_handle.ctl.file.as_raw_fd(), &mut cmd)? };
        ensure!(status == 0, "Command completed with status {}", status);
        Ok(())
    }

    pub fn len(&self) -> anyhow::Result<u64> {
        let mut cmd =
            super::NvmeCmd::identify(self.ns_handle.nsid, 5, 0, 0, CommandSet::SubsystemMemory);
        let _ = cmd.attach_data(vec![0; 4096].into_boxed_slice());
        let status =
            unsafe { super::nvme_admin_cmd(self.ns_handle.ctl.file.as_raw_fd(), &mut cmd) }?;
        ensure!(status == 0, "Command completed with status {}", status);
        let t = cmd.get_data().expect("Data vanished");

        Ok(u64::from_be_bytes(t[0..8].try_into().unwrap()))
    }
}

#[repr(u8)]
#[derive(Debug)]
pub enum SlmOpcode {
    Copy = 1,
    Read = 2,
    Fill = 4,
    Write = 5,
}
