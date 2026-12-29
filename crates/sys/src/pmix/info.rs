//! The attributes that `PMIx` calls are given: keys with typed values, among them arrays of
//! further attributes.

use std::ffi::{CString, c_void};
use std::io;

use libc::c_char;

const MAX_KEYLEN: usize = 511;

pub(super) const SERVER_TMPDIR: &str = "pmix.srvr.tmpdir";
pub(super) const SYSTEM_TMPDIR: &str = "pmix.sys.tmpdir";
pub(super) const JOBID: &str = "pmix.jobid";
pub(super) const UNIV_SIZE: &str = "pmix.univ.size";
pub(super) const JOB_SIZE: &str = "pmix.job.size";
pub(super) const MAX_PROCS: &str = "pmix.max.size";
pub(super) const APP_SIZE: &str = "pmix.app.size";
pub(super) const APPNUM: &str = "pmix.appnum";
pub(super) const APPLDR: &str = "pmix.aldr";
pub(super) const NPROC_OFFSET: &str = "pmix.offset";
pub(super) const NUM_NODES: &str = "pmix.num.nodes";
pub(super) const NODE_MAP: &str = "pmix.nmap";
pub(super) const PROC_MAP: &str = "pmix.pmap";
pub(super) const NODEID: &str = "pmix.nodeid";
pub(super) const HOSTNAME: &str = "pmix.hname";
pub(super) const NODE_SIZE: &str = "pmix.node.size";
pub(super) const LOCAL_SIZE: &str = "pmix.local.size";
pub(super) const LOCAL_PEERS: &str = "pmix.lpeers";
pub(super) const LOCALLDR: &str = "pmix.lldr";
pub(super) const TMPDIR: &str = "pmix.tmpdir";
pub(super) const NSDIR: &str = "pmix.nsdir";
pub(super) const RMCLEAN: &str = "pmix.tdir.rmclean";
pub(super) const PROC_DATA: &str = "pmix.pdata";
pub(super) const RANK: &str = "pmix.rank";
pub(super) const APP_RANK: &str = "pmix.apprank";
pub(super) const GLOBAL_RANK: &str = "pmix.grank";
pub(super) const LOCAL_RANK: &str = "pmix.lrank";
pub(super) const NODE_RANK: &str = "pmix.nrank";

/// `pmix_data_type_t` of what is used here.
mod kind {
    pub(super) const BOOL: u16 = 1;
    pub(super) const STRING: u16 = 3;
    pub(super) const UINT16: u16 = 13;
    pub(super) const UINT32: u16 = 14;
    pub(super) const INFO: u16 = 24;
    pub(super) const DATA_ARRAY: u16 = 39;
    pub(super) const PROC_RANK: u16 = 40;
}

/// The union in `pmix_value_t`. Its largest member, `pmix_envar_t`, is as large as three
/// pointers.
#[repr(C)]
#[derive(Clone, Copy)]
union Data {
    flag: bool,
    string: *const c_char,
    uint16: u16,
    uint32: u32,
    array: *const DataArray,
    room: [usize; 3],
}

/// `pmix_value_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Value {
    kind: u16,
    data: Data,
}

/// `pmix_info_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Info {
    key: [c_char; MAX_KEYLEN + 1],
    flags: u32,
    value: Value,
}

/// `pmix_data_array_t`.
#[repr(C)]
struct DataArray {
    kind: u16,
    size: usize,
    array: *const Info,
}

// As `offsetof` and `sizeof` say for `OpenPMIx` 3 to 5.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Value>() == 32);
    assert!(size_of::<Info>() == 552);
    assert!(std::mem::offset_of!(Info, value) == 520);
    assert!(size_of::<DataArray>() == 24);
};

/// A list of attributes and what they point at, which stays where it is while the list does.
#[derive(Default)]
pub(super) struct Infos {
    list: Vec<Info>,
    strings: Vec<CString>,
    /// The arrays of attributes within, each with its header.
    arrays: Vec<(Box<DataArray>, Vec<Info>)>,
}

impl Infos {
    fn push(&mut self, key: &str, kind: u16, data: Data) -> io::Result<()> {
        if key.len() > MAX_KEYLEN {
            return Err(io::Error::other("an attribute name is too long"));
        }
        let mut info = Info {
            key: [0; MAX_KEYLEN + 1],
            flags: 0,
            value: Value { kind, data },
        };
        for (slot, byte) in info.key.iter_mut().zip(key.bytes()) {
            *slot = byte as c_char;
        }
        self.list.push(info);
        Ok(())
    }

    pub(super) fn string(&mut self, key: &str, value: &str) -> io::Result<()> {
        let value = CString::new(value)?;
        let data = Data {
            string: value.as_ptr(),
        };
        self.strings.push(value);
        self.push(key, kind::STRING, data)
    }

    fn number(&mut self, key: &str, kind: u16, number: u32) -> io::Result<()> {
        let mut data = Data { room: [0; 3] };
        data.uint32 = number;
        self.push(key, kind, data)
    }

    pub(super) fn u32(&mut self, key: &str, number: u32) -> io::Result<()> {
        self.number(key, kind::UINT32, number)
    }

    /// A rank, which `PMIx` types apart from other numbers.
    pub(super) fn rank(&mut self, key: &str, rank: u32) -> io::Result<()> {
        self.number(key, kind::PROC_RANK, rank)
    }

    pub(super) fn u16(&mut self, key: &str, number: u16) -> io::Result<()> {
        let mut data = Data { room: [0; 3] };
        data.uint16 = number;
        self.push(key, kind::UINT16, data)
    }

    pub(super) fn flag(&mut self, key: &str, on: bool) -> io::Result<()> {
        let mut data = Data { room: [0; 3] };
        data.flag = on;
        self.push(key, kind::BOOL, data)
    }

    /// Adds an attribute whose value is a list of attributes.
    pub(super) fn array(&mut self, key: &str, inner: Infos) -> io::Result<()> {
        let Infos {
            list,
            strings,
            arrays,
        } = inner;
        let header = Box::new(DataArray {
            kind: kind::INFO,
            size: list.len(),
            array: list.as_ptr(),
        });
        let data = Data {
            array: std::ptr::from_ref(&*header),
        };
        self.strings.extend(strings);
        self.arrays.extend(arrays);
        self.arrays.push((header, list));
        self.push(key, kind::DATA_ARRAY, data)
    }

    /// The list as the library takes it: where it begins and how long it is. It must not be
    /// added to while the library looks at it.
    pub(super) fn raw(&mut self) -> (*mut c_void, usize) {
        (self.list.as_mut_ptr().cast(), self.list.len())
    }
}
