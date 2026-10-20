use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use anyhow::ensure;
use log::debug;

const NVME_MAGIC: char = 'N';
const NVME_ADMIN64_CMD: u8 = 0x47;
const NVME_IO64_CMD: usize = 0x48;


struct NvmeController {
    file: File,
    namespaces: HashMap<u32, u8>,
}

impl NvmeController {
    fn new<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let ctl = File::open(path)?;
        Ok(
            Self {
                file: ctl,
                namespaces: HashMap::new(),
            }
        )
    }

    fn ns_fetch(&mut self) -> anyhow::Result<()> {
        let mut last = 0;
        let exit = false;
        while !exit {
            let mut cmd = NvmeCmd::identify(last, 2, 0, 0, CommandSet::default());
            let _ = unsafe { nvme_admin_cmd(self.file.as_raw_fd(), &mut cmd)? };
            for i in cmd.get_data().unwrap().chunks(4) {
                let nsid = u32::from_le_bytes(i.try_into().unwrap());
                last = nsid;

                let mut get_descriptors = NvmeCmd::identify(nsid, 3, 0, 0, CommandSet::default());
                let rc = unsafe { nvme_admin_cmd(self.file.as_raw_fd(), &mut get_descriptors)? };
                let data = get_descriptors.get_data().unwrap();

                let csi = DescriptorListParser::new(&data)
                    .find(|e| if let NsDescriptor::CommandSetId(_) = e {true} else {false})
                    .map(|c| if let NsDescriptor::CommandSetId(e) = c {e} else {unreachable!()} )
                    .unwrap_or(CommandSet::default() as u8);

                self.namespaces.insert(nsid,csi);
            }
        }

        Ok(())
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

struct NvmeCmd {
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
    rsvd2: u32,
    result: u64,
}

impl NvmeCmd {
    fn attach_data(&mut self, data: Box<[u8]>) -> anyhow::Result<()> {
        ensure!(data.len() <= u32::MAX as usize, "data is too large");
        ensure!(self.addr == 0, "Data already assigned");
        let t = Box::leak(data);
        // Exposes provenance
        self.addr = t.as_ptr().addr() as u64;
        self.data_len = t.len() as u32;
        Ok(())
    }

    fn get_data(&mut self) -> Option<Box<[u8]>> {
        let addr = std::mem::take(&mut self.addr);
        if addr == 0 {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(std::ptr::with_exposed_provenance_mut(addr as usize), self.data_len as usize) };
        Some(unsafe { Box::from_raw(slice) })
    }
}

impl NvmeCmd {
    fn identify(nsid: u32, cns: u8, cid: u16, cmd_specific_id: u16, cmd_set: CommandSet) -> Self {
        let cdw10 = cns as u32 | ((cid as u32) << 16);
        let cdw11 = cmd_specific_id as u32 | ((cmd_set as u32) << 24);
        let mut this = Self {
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
            timeout_ms: 0,
            rsvd2: 0,
            result: 0,
        };

        let Ok(()) = this.attach_data(vec![0u8;0x1000].into_boxed_slice()) else {unreachable!()};
        this
    }
}

nix::ioctl_readwrite!(nvme_admin_cmd, NVME_MAGIC, NVME_ADMIN64_CMD, NvmeCmd);
nix::ioctl_readwrite!(nvme_io_cmd, NVME_MAGIC, NVME_IO64_CMD, NvmeCmd);

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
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
            (1,8) => NsDescriptor::IeeeExtendedUniqueId(u64::from_le_bytes(self.raw[self.pos + 4..self.pos + 4 + 8].try_into().unwrap())),
            (2,16) => NsDescriptor::NsGloballyUniqueId(u128::from_le_bytes(self.raw[self.pos + 4..self.pos + 4 + 16].try_into().unwrap())),
            (3,16) => NsDescriptor::NsUuid(u128::from_le_bytes(self.raw[self.pos + 4..self.pos + 4 + 16].try_into().unwrap())),
            (3,1) => NsDescriptor::CommandSetId(self.raw[self.pos + 4]),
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