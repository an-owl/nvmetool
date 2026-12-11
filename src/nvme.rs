use anyhow::ensure;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::fs::File;
use std::iter::FusedIterator;
use std::marker::PhantomData;
use std::os::fd::AsRawFd;
use std::path::Path;
use tracing::{error, info, instrument, warn};

const NVME_MAGIC: char = 'N';
const NVME_ADMIN_CMD: u8 = 0x41;
const NVME_IO_CMD: usize = 0x43;
const DEFAULT_TIMEOUT: u32 = 500;

pub mod compute;
pub mod subsys_mem;

pub struct NvmeController {
    file: File,
    namespaces: HashMap<u32, u8>,
}

impl NvmeController {
    pub fn new<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let ctl = File::open(path)?;
        Ok(Self {
            file: ctl,
            namespaces: HashMap::new(),
        })
    }

    #[instrument(skip(self))]
    pub fn ns_fetch(&mut self) -> anyhow::Result<()> {
        let mut last = 0;
        'main: loop {
            let cmd = NvmeCmd::identify(last, 2, 0, 0, CommandSet::default());
            let data_buff = vec![0; 4096];
            let mut cmd = cmd.attach_data(&data_buff).unwrap();
            send_admin_command(&self.file, &mut cmd)?;
            drop(cmd);
            for i in data_buff.chunks(4) {
                let nsid = u32::from_le_bytes(i.try_into().unwrap());
                last = nsid;
                if nsid == 0 {
                    break 'main;
                }

                let data = vec![0; 4096];
                let mut get_descriptors = NvmeCmd::identify(nsid, 3, 0, 0, CommandSet::default())
                    .attach_data(&data)
                    .unwrap();
                send_admin_command(&self.file, &mut get_descriptors)?;
                drop(get_descriptors);

                let csi = DescriptorListParser::new(&data)
                    .find(|e| {
                        if let NsDescriptor::CommandSetId(_) = e {
                            true
                        } else {
                            false
                        }
                    })
                    .map(|c| {
                        if let NsDescriptor::CommandSetId(e) = c {
                            e
                        } else {
                            unreachable!()
                        }
                    })
                    .unwrap_or(CommandSet::default() as u8);

                info!("Found NS {nsid} with command set {csi}");

                self.namespaces.insert(nsid, csi);
            }
        }

        Ok(())
    }

    /// Returns the namespace and associated
    pub fn namespaces(&self) -> &HashMap<u32, u8> {
        &self.namespaces
    }

    pub fn ns_handle(&self, nsid: u32) -> Option<NsHandle<'_>> {
        let cns = *self.namespaces.get(&nsid)?;

        let command_set = match cns {
            0 => CommandSet::NvmIo,
            1 => CommandSet::KeyValue,
            2 => CommandSet::ZonedNameSpace,
            3 => CommandSet::SubsystemMemory,
            4 => CommandSet::ComputationalPrograms,
            e => {
                warn!("Unknown command set ID: {e}");
                return None;
            }
        };

        Some(NsHandle {
            ctl: self,
            nsid,
            command_set,
        })
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Debug, Default)]
pub enum CommandSet {
    #[default]
    NvmIo = 0,
    KeyValue = 1,
    ZonedNameSpace = 2,
    SubsystemMemory = 3,
    ComputationalPrograms = 4,
}

#[repr(C)]
struct NvmeCmd<'a> {
    opcode: u8,
    flags: u8,
    rsvd1: u16,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    metadata: u64,
    addr: u64,
    metadata_len: u32,
    data_len: u32,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
    timeout_ms: u32,
    /// Contains the command result.
    ///
    /// If the controller returned a non-zero status then the return code will be [nix::errno::Errno::EFAULT],
    /// and this field shall contain the status.
    /// If the command completed successfully then this contains the command specific status.
    result: u32,
    phantom: PhantomData<&'a u8>,
}

impl<'a> NvmeCmd<'a> {
    fn attach_data<'b>(mut self, data: &'b [u8]) -> anyhow::Result<NvmeCmd<'b>> {
        ensure!(data.len() <= u32::MAX as usize, "data is too large");
        ensure!(data.len() & 3 == 0, "Data len must be a multiple of 4");

        if data.len() > 0 {
            ensure!(data.as_ptr().addr() & 3 == 0, "Data must be aligned to 4");
            self.addr = data.as_ptr().addr() as u64;
            self.data_len = data.len() as u32;
        } else {
            self.addr = 0;
            self.data_len = 0;
        }

        // SAFETY: Self must have a lifetime of 'b
        // The lifetime 'a is forgotten
        Ok(unsafe { std::mem::transmute(self) })
    }
}

impl NvmeCmd<'static> {
    /// Returns a command struct for an identify command. The caller should attach a 4K buffer
    fn identify(nsid: u32, cns: u8, cid: u16, cmd_specific_id: u16, cmd_set: CommandSet) -> Self {
        let cdw10 = cns as u32 | ((cid as u32) << 16);
        let cdw11 = cmd_specific_id as u32 | ((cmd_set as u32) << 24);
        Self {
            opcode: AdminCommand::Identify as u8,
            flags: 0,
            rsvd1: 0,
            nsid,
            cdw2: 0,
            cdw3: 0,
            metadata: 0,
            addr: 0,
            metadata_len: 0,
            data_len: 0,
            cdw10,
            cdw11,
            cdw12: 0,
            cdw13: 0,
            cdw14: 0,
            cdw15: 0,
            timeout_ms: DEFAULT_TIMEOUT,
            result: 0,
            phantom: PhantomData,
        }
    }

    fn key_value(nsid: u32, opcode: KvOpcode, key: Key) -> Self {
        let cdw2 = u32::from_le_bytes(key.key[0..4].try_into().unwrap());
        let cdw3 = u32::from_le_bytes(key.key[4..8].try_into().unwrap());
        let cdw11 = key.len as u32;
        let cdw14 = u32::from_le_bytes(key.key[8..12].try_into().unwrap());
        let cdw15 = u32::from_le_bytes(key.key[12..16].try_into().unwrap());
        Self {
            opcode: opcode as u8,
            flags: 0,
            rsvd1: 0,
            nsid,
            cdw2,
            cdw3,
            metadata: 0,
            addr: 0,
            metadata_len: 0,
            data_len: 0,
            cdw10: 0,
            cdw11,
            cdw12: 0,
            cdw13: 0,
            cdw14,
            cdw15,
            timeout_ms: DEFAULT_TIMEOUT,
            result: 0,
            phantom: PhantomData,
        }
    }

    fn mem_at(nsid: u32, opcode: subsys_mem::SlmOpcode, offset: u64, len: u32) -> Self {
        Self {
            opcode: opcode as u8,
            flags: 0,
            rsvd1: 0,
            nsid,
            cdw2: 0,
            cdw3: 0,
            metadata: 0,
            addr: 0,
            metadata_len: 0,
            data_len: 0,
            cdw10: offset as u32,
            cdw11: (offset >> 32) as u32,
            cdw12: len,
            cdw13: 0,
            cdw14: 0,
            cdw15: 0,
            timeout_ms: DEFAULT_TIMEOUT,
            result: 0,
            phantom: PhantomData,
        }
    }
}

nix::ioctl_readwrite!(nvme_admin_cmd, NVME_MAGIC, NVME_ADMIN_CMD, NvmeCmd);
nix::ioctl_readwrite!(nvme_io_cmd, NVME_MAGIC, NVME_IO_CMD, NvmeCmd);

fn send_io_command(file: &File, cmd: &mut NvmeCmd) -> anyhow::Result<()> {
    let status = unsafe { nvme_io_cmd(file.as_raw_fd(), cmd)? };

    if status != 0 {
        warn!("Command raw status: {:#x}", status);

        // SAFETY: This is safe
        let errno = unsafe { libnvme_sys::nvme_status_to_errno(status, false) };
        Err(nix::errno::Errno::from_raw(errno as i32))?
    };

    Ok(())
}

fn send_admin_command(file: &File, cmd: &mut NvmeCmd) -> anyhow::Result<()> {
    let status = unsafe { nvme_admin_cmd(file.as_raw_fd(), cmd)? };

    if status != 0 {
        warn!("Command raw status: {:#x}", status);

        // SAFETY: This is safe
        let errno = unsafe { libnvme_sys::nvme_status_to_errno(status, false) };
        Err(nix::errno::Errno::from_raw(errno as i32))?
    };

    Ok(())
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
#[allow(dead_code)]
pub(crate) enum AdminCommand {
    DeleteIoSubmissionQueue = 0x00,
    CreateIoSubmissionQueue = 0x01,
    GetLogPage = 0x02,
    DeleteIoCompletionQueue = 0x04,
    CreateIoCompletionQueue = 0x05,
    Identify = 0x06,
    Abort = 0x08,
    SetFeatures = 0x9,
    GetFeatures = 0xA,
    AsyncEventReq = 0xc,
    NamespaceManagement = 0xd,
    FirmwareCommit = 0x10,
    FirmwareImageDownload = 0x11,
    DeviceSelfTest = 0x14,
    NamespaceAttachment = 0x15,
    KeepAlive = 0x18,
    DirectiveSend = 0x19,
    DirectiveReceive = 0x1a,
    VirtualizationManagement = 0x1c,
    NvmeMiSend = 0x1d,
    NvmeMiReceive = 0x1e,
    CapacityManagement = 0x20,
    DiscoveryInformationManagement = 0x21,
    FabricZoningReceive = 0x22,
    Lockdown = 0x24,
    FabricZoningLookup = 0x25,
    ClearExportedNvmResourceConfig = 0x28,
    FabricZoningSend = 0x29,
    CreateExportedNvmSubsystem = 0x2A,
    ManageExportedNvmSubsystem = 0x2d,
    ManageExportedNamespace = 0x31,
    ManageExportedPort = 0x35,
    CrossControllerReset = 0x38,
    SendDiscoveryLogPage = 0x39,
    TrackSend = 0x3d,
    TrackReceive = 0x3e,
    MigrationSend = 0x41,
    MigrationReceive = 0x42,
    ControllerDataQueue = 0x45,
    DoorbellBufferConfig = 0x7c,
    Fabrics = 0xf7,
    FormatNvm = 0x80,
    SecuritySend = 0x81,
    SecurityReceive = 0x82,
    Sanitize = 0x84,
    LoadProgram = 0x85,
    GetLbaStatus = 0x86,
    ProgramActivationManagement = 0x88,
    MemoryRangeSetManagement = 0x89,
    SanitizeNamespace = 0x8c,
}

struct DescriptorListParser<'a> {
    raw: &'a [u8],
    pos: usize,
}

impl<'a> DescriptorListParser<'a> {
    fn new(raw: &'a [u8]) -> Self {
        Self { raw, pos: 0 }
    }
}

impl<'a> Iterator for DescriptorListParser<'a> {
    type Item = NsDescriptor;

    fn next(&mut self) -> Option<Self::Item> {
        let rc = match (self.raw[self.pos], self.raw[self.pos + 1]) {
            (1, 8) => NsDescriptor::IeeeExtendedUniqueId(u64::from_le_bytes(
                self.raw[self.pos + 4..self.pos + 4 + 8].try_into().unwrap(),
            )),
            (2, 16) => NsDescriptor::NsGloballyUniqueId(u128::from_le_bytes(
                self.raw[self.pos + 4..self.pos + 4 + 16]
                    .try_into()
                    .unwrap(),
            )),
            (3, 16) => NsDescriptor::NsUuid(u128::from_le_bytes(
                self.raw[self.pos + 4..self.pos + 4 + 16]
                    .try_into()
                    .unwrap(),
            )),
            (4, 1) => NsDescriptor::CommandSetId(self.raw[self.pos + 4]),
            _ => return None,
        };

        self.pos += rc.len();
        Some(rc)
    }
}

enum NsDescriptor {
    IeeeExtendedUniqueId(u64),
    NsGloballyUniqueId(u128),
    NsUuid(u128),
    CommandSetId(u8),
}

impl NsDescriptor {
    pub const fn len(&self) -> usize {
        let payload = match self {
            NsDescriptor::IeeeExtendedUniqueId(n) => size_of_val(n),
            NsDescriptor::NsGloballyUniqueId(n) => size_of_val(n),
            NsDescriptor::NsUuid(n) => size_of_val(n),
            NsDescriptor::CommandSetId(n) => size_of_val(n),
        };
        payload + 4
    }
}

#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct Key {
    len: u8,
    key: [u8; 16],
}

impl Display for Key {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let n = u128::from_le_bytes(self.key);
        let width = self.len * 2;
        write!(f, "{:#0width$x}", n, width = width as usize)
    }
}

impl Key {
    pub fn from_slice(slice: &[u8]) -> anyhow::Result<Self> {
        ensure!(slice.len() <= 16, "invalid key length");
        let mut k_raw = [0; _];
        k_raw[..slice.len()].copy_from_slice(slice);

        Ok(Self {
            key: k_raw,
            len: slice.len() as u8,
        })
    }
}

pub struct NsHandle<'a> {
    ctl: &'a NvmeController,
    nsid: u32,
    command_set: CommandSet,
}

impl<'a> NsHandle<'a> {
    pub fn into_cmd_set_handle(self) -> Result<CommandSetHandle<'a>, Self> {
        match self.command_set {
            CommandSet::KeyValue => Ok(CommandSetHandle::KeyValue(KeyValueNs { ns_handle: self })),
            CommandSet::SubsystemMemory => Ok(CommandSetHandle::SubsysLocalMemory(self.into())),
            CommandSet::ComputationalPrograms => Ok(CommandSetHandle::Compute(self.into())),
            _ => Err(self),
        }
    }

    pub fn nsid(&self) -> u32 {
        self.nsid
    }
}

pub enum CommandSetHandle<'a> {
    KeyValue(KeyValueNs<'a>),
    SubsysLocalMemory(subsys_mem::MemNsHandle<'a>),
    Compute(compute::ComputeNsHandle<'a>),
}

pub struct KeyValueNs<'a> {
    ns_handle: NsHandle<'a>,
}

impl<'a> KeyValueNs<'a> {
    /// The status when a given key does not exist.
    const STATUS_KEY_DOES_NOT_EXIST: std::ffi::c_int = 0x87;

    pub fn list_commands(&self) -> &'static [&'static str] {
        &["Delete", "Exist", "List", "Retrieve", "Store"]
    }

    pub fn store(&self, key: Key, data: Box<[u8]>) -> anyhow::Result<()> {
        let mut cmd = NvmeCmd::key_value(self.ns_handle.nsid, KvOpcode::Store, key)
            .attach_data(&data)
            .unwrap();
        send_io_command(&self.ns_handle.ctl.file, &mut cmd)
    }

    pub fn list_raw(&self, key: Key, out_buff: &[u8]) -> anyhow::Result<()> {
        let mut cmd =
            NvmeCmd::key_value(self.ns_handle.nsid, KvOpcode::List, key).attach_data(out_buff)?;
        cmd.cdw10 = out_buff.len().try_into()?;
        send_io_command(&self.ns_handle.ctl.file, &mut cmd)
    }

    pub fn list(&self, start_key: Key, buffer: Box<[u8]>) -> anyhow::Result<KeyList> {
        self.list_raw(start_key, &buffer)?;
        let kl = KeyList { data: buffer };
        info!("Got key list with length {}", kl.len());
        Ok(kl)
    }

    pub fn retrieve(&self, key: Key, out_buff: &[u8]) -> anyhow::Result<u64> {
        let mut cmd = NvmeCmd::key_value(self.ns_handle.nsid, KvOpcode::Retrieve, key)
            .attach_data(out_buff)?;
        cmd.cdw10 = out_buff.len().try_into()?;
        send_io_command(&self.ns_handle.ctl.file, &mut cmd)?;

        Ok(cmd.result as u64)
    }

    #[instrument(skip_all, fields(key = %key))]
    pub fn exist(&self, key: Key) -> anyhow::Result<bool> {
        let mut cmd = NvmeCmd::key_value(self.ns_handle.nsid, KvOpcode::Exist, key);
        let rc = unsafe { nvme_io_cmd(self.ns_handle.ctl.file.as_raw_fd(), &mut cmd) };
        match rc {
            Ok(0) => {
                info!(result = cmd.result, "Key is present");
                Ok(true)
            }
            Ok(Self::STATUS_KEY_DOES_NOT_EXIST) => {
                info!(result = cmd.result, "Key not present");
                Ok(false)
            }
            Ok(e) => anyhow::bail!("Unknown NVMe error {e:#x}"),
            Err(e) => {
                error!(result = cmd.result, "Got error code {}", e);
                Err(e)?
            }
        }
    }

    pub fn delete(&self, key: Key) -> anyhow::Result<()> {
        let mut cmd = NvmeCmd::key_value(self.ns_handle.nsid, KvOpcode::Delete, key);
        send_io_command(&self.ns_handle.ctl.file, &mut cmd)
    }
}

pub enum KvOpcode {
    Flush = 0,
    Store = 0x1,
    Retrieve = 0x2,
    List = 0x6,
    Delete = 0x10,
    Exist = 0x14,
}

pub struct KeyList {
    data: Box<[u8]>,
}

impl KeyList {
    pub fn len(&self) -> usize {
        u32::from_le_bytes(self.data[0..4].try_into().unwrap()) as usize
    }

    pub fn iter(&self) -> KeyListIter<'_> {
        KeyListIter {
            key_list: self,
            count: 0,
            pos: 4,
        }
    }

    pub fn to_raw(self) -> Box<[u8]> {
        self.data
    }

    pub fn is_last(&self) -> bool {
        // If we fetch the last key in the previous list,
        // and it's the last key then this list will only contain that key.
        // Unless there are no keys, then its `0`
        u32::from_le_bytes(self.data[0..4].try_into().unwrap()) as usize <= 1
    }
}

pub struct KeyListIter<'a> {
    key_list: &'a KeyList,
    count: u32,
    pos: usize,
}

impl Iterator for KeyListIter<'_> {
    type Item = Key;
    fn next(&mut self) -> Option<Self::Item> {
        if self.count as usize == self.key_list.len() {
            return None;
        }
        let key_len = self.key_list.data[self.pos] as usize;
        let k = Key::from_slice(&self.key_list.data[self.pos + 2..self.pos + 2 + key_len])
            .inspect_err(|e| error!("Invalid key len, aborting iterator - {e}"))
            .ok()?;
        self.pos += (key_len + 2).next_multiple_of(4);
        self.count += 1;
        Some(k)
    }
}

impl FusedIterator for KeyListIter<'_> {}

impl ExactSizeIterator for KeyListIter<'_> {
    fn len(&self) -> usize {
        self.key_list.len()
    }
}
