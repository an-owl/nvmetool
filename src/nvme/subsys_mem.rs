use crate::nvme::{CommandSet, NsHandle};
use anyhow::ensure;
use std::fs::File;

pub struct MemNsHandle<'a> {
    ns_handle: NsHandle<'a>,
}

impl MemNsHandle<'_> {
    pub fn read(&self, pos: u64, buf: &[u8]) -> anyhow::Result<()> {
        ensure!(
            (pos as usize | buf.len() | (&raw const buf[0]).addr()) & 0b11 != 0,
            "data must be aligned to 4"
        );

        let mut cmd = super::NvmeCmd::mem_at(
            self.ns_handle.nsid,
            SlmOpcode::Read,
            pos,
            buf.len().try_into()?,
        )
        .attach_data(&buf)
        .unwrap();
        super::send_io_command(&self.ns_handle.ctl.file, &mut cmd)?;

        Ok(())
    }

    pub fn write(&self, pos: u64, buf: &[u8]) -> anyhow::Result<()> {
        ensure!(
            (pos as usize | buf.len()) & 0b11 != 0,
            "data must be aligned to 4"
        );

        let mut cmd = super::NvmeCmd::mem_at(
            self.ns_handle.nsid,
            SlmOpcode::Write,
            pos,
            buf.len().try_into()?,
        )
        .attach_data(&buf)
        .unwrap();

        super::send_io_command(&self.ns_handle.ctl.file, &mut cmd)?;

        Ok(())
    }

    pub fn fill(&self, pos: u64, len: u32) -> anyhow::Result<()> {
        ensure!((pos as u32 | len) & 0b11 != 0, "data must be aligned to 4");

        let mut cmd = super::NvmeCmd::mem_at(self.ns_handle.nsid, SlmOpcode::Fill, pos, len);
        super::send_io_command(&self.ns_handle.ctl.file, &mut cmd)?;

        Ok(())
    }

    pub fn len(&self) -> anyhow::Result<u64> {
        let buf = vec![0; 4096];
        let mut cmd =
            super::NvmeCmd::identify(self.ns_handle.nsid, 5, 0, 0, CommandSet::SubsystemMemory)
                .attach_data(&buf)
                .unwrap();
        super::send_admin_command(&self.ns_handle.ctl.file, &mut cmd)?;

        Ok(u64::from_be_bytes(buf[0..8].try_into().unwrap()))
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
