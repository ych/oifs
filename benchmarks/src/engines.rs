use crate::stats::BenchDurability;
use oifs::disk::CompressionMode;
use oifs::{
    DiskManager, DurabilityMode, FilterConfig, KvOptions, KvReadSession, KvTable, KvWriteBatch,
    ReadSession, StorageMode,
};
use redb::{Database, Durability as RedbDurability, TableDefinition};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const BUCKET_COUNT: usize = 64;
const KV_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");

pub fn bucket_dir_name(bucket: usize) -> String {
    format!("b{bucket:02x}")
}

pub fn make_key_name(idx: usize) -> String {
    format!("k_{idx:06}")
}

pub struct OifsEngine {
    pub dm: DiskManager,
    pub buckets: [u64; BUCKET_COUNT],
}

impl OifsEngine {
    pub fn open(
        path: &Path,
        total_bytes: u64,
        mode: StorageMode,
        durability: BenchDurability,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let dm = match mode {
            StorageMode::Mmap => DiskManager::open_journaled(path, total_bytes)?,
            StorageMode::FileIo => DiskManager::open_file_io_journaled(path, total_bytes)?,
        };
        dm.set_durability_mode(match durability {
            BenchDurability::Lazy => DurabilityMode::Lazy,
            BenchDurability::Strict => DurabilityMode::Strict,
        });

        let mut wb = dm.begin_write_batch();
        for b in 0..BUCKET_COUNT {
            wb.mkdir(0, bucket_dir_name(b));
        }
        let res = wb.commit()?;
        let mut buckets = [0u64; BUCKET_COUNT];
        buckets.copy_from_slice(&res.created_inodes[..BUCKET_COUNT]);

        Ok(Self { dm, buckets })
    }

    pub fn batch_put_raw(
        &self,
        keys: &[(usize, String)],
        payloads: &[Vec<u8>],
    ) -> Result<Vec<u64>, Box<dyn std::error::Error>> {
        let mut wb = self.dm.begin_write_batch();
        for (i, (bucket_idx, name)) in keys.iter().enumerate() {
            wb.create_file_with_data(
                self.buckets[*bucket_idx],
                name.as_str(),
                payloads[i].as_slice(),
                CompressionMode::Never,
            );
        }
        let res = wb.commit()?;
        Ok(res.created_inodes)
    }

    pub fn batch_put_seekable_delta(
        &self,
        keys: &[(usize, String)],
        payloads: &[Vec<u8>],
        typesize: u8,
    ) -> Result<Vec<u64>, Box<dyn std::error::Error>> {
        let mut wb = self.dm.begin_write_batch();
        let mode = CompressionMode::Seekable {
            chunk_size: 65536,
            level: 1,
        };
        let filters = FilterConfig::delta_only(typesize);
        for (i, (bucket_idx, name)) in keys.iter().enumerate() {
            wb.create_file_with_data_with_filters(
                self.buckets[*bucket_idx],
                name.as_str(),
                payloads[i].as_slice(),
                mode,
                filters,
            );
        }
        let res = wb.commit()?;
        Ok(res.created_inodes)
    }

    pub fn single_put_raw(
        &self,
        bucket_idx: usize,
        name: &str,
        data: &[u8],
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let ino = self.dm.create_file_with_data(
            self.buckets[bucket_idx],
            name,
            data,
            CompressionMode::Never,
        )?;
        Ok(ino)
    }

    pub fn begin_read(&self) -> ReadSession<'_> {
        self.dm.begin_read()
    }

    #[inline]
    pub fn read_by_key_with_session<F: FnMut(&[u8]) -> u64>(
        &self,
        session: &ReadSession<'_>,
        bucket_idx: usize,
        name: &str,
        mut consume: F,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let ino = session.lookup(self.buckets[bucket_idx], name)?;
        let fh = session.open_file(ino)?;
        let len = fh.size() as usize;
        if let Some(pinned) = fh.pinned_slice(0, len)? {
            return Ok(consume(pinned.as_slice()));
        }
        let buf = fh.read_all()?;
        Ok(consume(&buf))
    }

    #[inline]
    pub fn read_slice_by_inode<F: FnMut(&[u8]) -> u64>(
        session: &ReadSession<'_>,
        inode_id: u64,
        offset: u64,
        len: usize,
        scratch: &mut [u8],
        mut consume: F,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let fh = session.open_file(inode_id)?;
        if let Some(pinned) = fh.pinned_slice(offset, len)? {
            return Ok(consume(pinned.as_slice()));
        }
        let n = fh.read_at(offset, &mut scratch[..len])?;
        Ok(consume(&scratch[..n]))
    }
}

pub struct OifsKvEngine {
    pub kv: KvTable,
}

impl OifsKvEngine {
    pub fn open(
        path: &Path,
        total_bytes: u64,
        mode: StorageMode,
        durability: BenchDurability,
        opts: KvOptions,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let dm = match mode {
            StorageMode::Mmap => DiskManager::open_journaled(path, total_bytes)?,
            StorageMode::FileIo => DiskManager::open_file_io_journaled(path, total_bytes)?,
        };
        dm.set_durability_mode(match durability {
            BenchDurability::Lazy => DurabilityMode::Lazy,
            BenchDurability::Strict => DurabilityMode::Strict,
        });
        let kv = dm.kv_open_table_with_options("kv", opts)?;
        Ok(Self { kv })
    }

    pub fn batch_put(
        &self,
        keys: &[(usize, String)],
        payloads: &[Vec<u8>],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut wb = KvWriteBatch::with_capacity(keys.len());
        for (i, (_, name)) in keys.iter().enumerate() {
            wb.put(name.as_bytes(), payloads[i].as_slice());
        }
        self.kv.write_batch(wb)?;
        Ok(())
    }

    #[inline]
    pub fn single_put(&self, name: &str, data: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        self.kv.put(name.as_bytes(), data)?;
        Ok(())
    }

    #[inline]
    pub fn begin_read(&self) -> KvReadSession<'_> {
        self.kv.read_session()
    }
}

pub struct RedbEngine {
    pub db: Database,
    durability: RedbDurability,
}

impl RedbEngine {
    pub fn open(
        path: &Path,
        durability: BenchDurability,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let db = Database::create(path)?;
        // Ensure empty table exists cleanly before timing read/write paths.
        {
            let wtx = db.begin_write()?;
            {
                let _ = wtx.open_table(KV_TABLE)?;
            }
            wtx.commit()?;
        }
        Ok(Self {
            db,
            durability: match durability {
                BenchDurability::Lazy => RedbDurability::None,
                BenchDurability::Strict => RedbDurability::Immediate,
            },
        })
    }

    pub fn batch_put(
        &self,
        keys: &[(usize, String)],
        payloads: &[Vec<u8>],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut wtx = self.db.begin_write()?;
        wtx.set_durability(self.durability);
        {
            let mut table = wtx.open_table(KV_TABLE)?;
            for (i, (_, name)) in keys.iter().enumerate() {
                table.insert(name.as_str(), payloads[i].as_slice())?;
            }
        }
        wtx.commit()?;
        Ok(())
    }

    pub fn single_put(&self, name: &str, data: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        let mut wtx = self.db.begin_write()?;
        wtx.set_durability(self.durability);
        {
            let mut table = wtx.open_table(KV_TABLE)?;
            table.insert(name, data)?;
        }
        wtx.commit()?;
        Ok(())
    }
}

pub struct HostFsEngine {
    pub root: PathBuf,
    strict: bool,
}

impl HostFsEngine {
    pub fn open(root: &Path, durability: BenchDurability) -> std::io::Result<Self> {
        fs::create_dir_all(root)?;
        for b in 0..BUCKET_COUNT {
            fs::create_dir_all(root.join(bucket_dir_name(b)))?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            strict: matches!(durability, BenchDurability::Strict),
        })
    }

    #[inline]
    pub fn entry_path(&self, bucket_idx: usize, name: &str) -> PathBuf {
        self.root.join(bucket_dir_name(bucket_idx)).join(name)
    }

    pub fn put_one(&self, bucket_idx: usize, name: &str, data: &[u8]) -> std::io::Result<()> {
        let p = self.entry_path(bucket_idx, name);
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&p)?;
        f.write_all(data)?;
        if self.strict {
            f.sync_data()?;
        }
        Ok(())
    }

    pub fn batch_put(&self, keys: &[(usize, String)], payloads: &[Vec<u8>]) -> std::io::Result<()> {
        for (i, (bucket_idx, name)) in keys.iter().enumerate() {
            let p = self.entry_path(*bucket_idx, name);
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&p)?;
            f.write_all(&payloads[i])?;
            if self.strict {
                f.sync_data()?;
            }
        }
        Ok(())
    }

    #[inline]
    pub fn read_all_into(&self, path: &Path, buf: &mut Vec<u8>) -> std::io::Result<()> {
        buf.clear();
        let mut f = File::open(path)?;
        std::io::Read::read_to_end(&mut f, buf)?;
        Ok(())
    }
}
