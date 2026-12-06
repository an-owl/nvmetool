use crate::nvme::{CommandSet, NsHandle};
use anyhow::ensure;
use std::collections::HashMap;
use std::fs::File;

pub struct MemNsHandle<'a> {
    ns_handle: NsHandle<'a>,
}

impl MemNsHandle<'_> {
    pub fn read(&self, pos: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        ensure!(
            (pos as usize | buf.len() | (&raw const buf[0]).addr()) & 0b11 == 0,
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
            (pos as usize | buf.len()) & 0b11 == 0,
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
        ensure!((pos as u32 | len) & 0b11 == 0, "data must be aligned to 4");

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

        Ok(u64::from_le_bytes(buf[0..8].try_into().unwrap()))
    }

    pub fn try_get_io(&self) -> anyhow::Result<MemOwnedIo> {
        let len = self.len()?;
        Ok(MemOwnedIo {
            file: self.ns_handle.ctl.file.try_clone()?,
            len,
            ns: self.ns_handle.nsid,
        })
    }
}

impl<'a> From<NsHandle<'a>> for MemNsHandle<'a> {
    fn from(handle: NsHandle<'a>) -> Self {
        Self { ns_handle: handle }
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

pub struct MemOwnedIo {
    file: File,
    len: u64,
    ns: u32,
}

impl MemOwnedIo {
    pub fn read(&self, offset: u64, buff: &mut [u8]) -> anyhow::Result<()> {
        let pctl = super::NvmeController {
            file: self.file.try_clone()?,
            namespaces: HashMap::new(),
        };

        // 3=D
        let pns = NsHandle {
            ctl: &pctl,
            nsid: self.ns,
            command_set: super::CommandSet::SubsystemMemory,
        };

        let handle = MemNsHandle { ns_handle: pns };

        handle.read(offset, buff)
    }

    pub fn write(&self, offset: u64, buff: &[u8]) -> anyhow::Result<()> {
        let pctl = super::NvmeController {
            file: self.file.try_clone()?,
            namespaces: HashMap::new(),
        };

        // 3=D
        let pns = NsHandle {
            ctl: &pctl,
            nsid: self.ns,
            command_set: CommandSet::SubsystemMemory,
        };

        let handle = MemNsHandle { ns_handle: pns };

        handle.write(offset, buff)
    }

    pub fn len(&self) -> u64 {
        self.len
    }
}
