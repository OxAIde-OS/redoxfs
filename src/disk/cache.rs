use std::collections::{HashMap, VecDeque};
use std::{cmp, ptr};
use syscall::error::Result;

use crate::BLOCK_SIZE;
use crate::disk::Disk;

const BS: usize = BLOCK_SIZE as usize;

/// Default cache size. The SP3 (#20) reads 20-35 MB binaries plus a 25 MB Mesa driver for
/// every app start at ~16-21 MB/s from the SD card; the former 16 MB FIFO was smaller than
/// one binary, so a sequential read evicted itself and nothing was ever re-used.
const DEFAULT_CACHE_MB: usize = 256;

fn copy_memory(src: &[u8], dest: &mut [u8]) -> usize {
    let len = cmp::min(src.len(), dest.len());
    unsafe { ptr::copy(src.as_ptr(), dest.as_mut_ptr(), len) };
    len
}

struct Entry {
    data: Box<[u8; BS]>,
    referenced: bool,
}

/// Block read cache with second-chance (CLOCK-like) eviction.
///
/// Write-through: every write goes to the inner disk first and the cache is updated only
/// after the inner write succeeded. If an inner write fails the affected blocks are dropped
/// from the cache (disk state unknown). Only complete blocks that the inner disk actually
/// returned are cached. Memory is allocated per block as it is used.
pub struct DiskCache<T> {
    inner: T,
    cache: HashMap<u64, Entry>,
    order: VecDeque<u64>,
    size: usize,
}

impl<T: Disk> DiskCache<T> {
    pub fn new(inner: T) -> Self {
        let mb = std::env::var("REDOXFS_CACHE_MB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_CACHE_MB);
        Self::with_size(inner, mb * 1024 * 1024 / BS)
    }

    pub fn with_size(inner: T, blocks: usize) -> Self {
        DiskCache {
            inner,
            cache: HashMap::new(),
            order: VecDeque::new(),
            size: cmp::max(blocks, 1),
        }
    }

    fn evict_one(&mut self) {
        // second chance: referenced entries get one more round
        let mut guard = self.order.len() * 2 + 1;
        while let Some(candidate) = self.order.pop_front() {
            match self.cache.get_mut(&candidate) {
                Some(e) if e.referenced && guard > 0 => {
                    e.referenced = false;
                    guard -= 1;
                    self.order.push_back(candidate);
                }
                Some(_) => {
                    self.cache.remove(&candidate);
                    return;
                }
                None => {} // stale order entry (invalidated), keep looking
            }
        }
    }

    fn insert(&mut self, i: u64, src: &[u8]) {
        if src.len() != BS {
            // never cache a partial block (would serve zero padding)
            self.cache.remove(&i);
            return;
        }
        if let Some(e) = self.cache.get_mut(&i) {
            e.data.copy_from_slice(src);
            e.referenced = true;
            return;
        }
        while self.cache.len() >= self.size {
            self.evict_one();
        }
        let mut data = Box::new([0u8; BS]);
        data.copy_from_slice(src);
        self.cache.insert(i, Entry { data, referenced: false });
        self.order.push_back(i);
        // keep `order` from growing with stale ids
        if self.order.len() > self.size * 2 {
            let cache = &self.cache;
            self.order.retain(|b| cache.contains_key(b));
        }
    }

    fn invalidate(&mut self, block: u64, len: usize) {
        for i in 0..len.div_ceil(BS) {
            self.cache.remove(&(block + i as u64));
        }
    }
}

impl<T: Disk> Disk for DiskCache<T> {
    async unsafe fn read_at(&mut self, block: u64, buffer: &mut [u8]) -> Result<usize> {
        let nblocks = buffer.len().div_ceil(BS);

        // serve from cache only if every block is present
        let all_cached = (0..nblocks).all(|i| self.cache.contains_key(&(block + i as u64)));
        if all_cached {
            let mut read = 0;
            for i in 0..nblocks {
                let start = i * BS;
                let end = cmp::min(start + BS, buffer.len());
                let e = self.cache.get_mut(&(block + i as u64)).unwrap();
                e.referenced = true;
                read += copy_memory(&e.data[..], &mut buffer[start..end]);
            }
            return Ok(read);
        }

        let read = unsafe { self.inner.read_at(block, buffer).await? };

        // cache only the complete blocks the disk really returned
        for i in 0..nblocks {
            let start = i * BS;
            if start + BS > read || start + BS > buffer.len() {
                break;
            }
            self.insert(block + i as u64, &buffer[start..start + BS]);
        }
        Ok(read)
    }

    async unsafe fn write_at(&mut self, block: u64, buffer: &[u8]) -> Result<usize> {
        match unsafe { self.inner.write_at(block, buffer).await } {
            Ok(written) => {
                for i in 0..buffer.len().div_ceil(BS) {
                    let start = i * BS;
                    let end = cmp::min(start + BS, buffer.len());
                    self.insert(block + i as u64, &buffer[start..end]);
                }
                Ok(written)
            }
            Err(err) => {
                self.invalidate(block, buffer.len());
                Err(err)
            }
        }
    }

    async unsafe fn write_at_batched(&mut self, batch: &[(u64, &[u8])]) -> Result<usize> {
        match unsafe { self.inner.write_at_batched(batch).await } {
            Ok(written) => {
                for (block, buffer) in batch {
                    for i in 0..buffer.len().div_ceil(BS) {
                        let start = i * BS;
                        let end = cmp::min(start + BS, buffer.len());
                        self.insert(block + i as u64, &buffer[start..end]);
                    }
                }
                Ok(written)
            }
            Err(err) => {
                for (block, buffer) in batch {
                    self.invalidate(*block, buffer.len());
                }
                Err(err)
            }
        }
    }

    fn size(&mut self) -> Result<u64> {
        self.inner.size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::DiskMemory;

    #[test]
    fn cache_coherent_with_writes_and_eviction() {
        let mut d = DiskCache::with_size(DiskMemory::new(64 * BLOCK_SIZE), 8);
        let a = vec![0xAAu8; BS * 4];
        let b = vec![0xBBu8; BS * 4];
        unsafe {
            pollster::block_on(d.write_at(0, &a)).unwrap();
            let mut r = vec![0u8; BS * 4];
            pollster::block_on(d.read_at(0, &mut r)).unwrap();
            assert_eq!(r, a);
            // overwrite must never serve stale data
            pollster::block_on(d.write_at(2, &b)).unwrap();
            let mut r = vec![0u8; BS * 6];
            pollster::block_on(d.read_at(0, &mut r)).unwrap();
            assert_eq!(&r[..BS * 2], &a[..BS * 2]);
            assert_eq!(&r[BS * 2..], &b[..]);
            // working set larger than the cache: still correct, bounded
            for k in 0..32u64 {
                pollster::block_on(d.write_at(k, &vec![k as u8; BS])).unwrap();
            }
            for k in 0..32u64 {
                let mut r = vec![0u8; BS];
                pollster::block_on(d.read_at(k, &mut r)).unwrap();
                assert!(r.iter().all(|&x| x == k as u8));
            }
            assert!(d.cache.len() <= 8);
        }
    }
}
