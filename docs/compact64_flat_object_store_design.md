# Compact64 與無目錄 Pattern-Aware Flat Object Store 設計備忘

> 日期：2026-12-22  
> 狀態：探索性架構討論紀錄（尚未實作；獨立於現有 256B POSIX Format v2–v5）

---

## 1. 背景與設計目標

OIFS 現有磁碟格式採經典 POSIX 設計（256B 固定 Inode、多層級 Indirect 指標樹、階層式目錄 `DirectoryEntry`）。本次討論針對另一類極致精簡的容器場景，評估全新格式方向的取捨：

- **不需要 FUSE / NFS 掛載**。
- **不需要階層目錄**（Flat Namespace），但**保留檔名**且檔名仍禁止包含 `/`。
- **自動偵測序列化檔名 pattern** 以大幅節省索引空間（例如 `Picture_xpark_1.jpg`、`Picture_xpark_2.jpg`、…、`Picture_xpark_999999.jpg`）。
- **Object Descriptor 壓進 64 Bytes**（對齊單一 CPU Cache Line），並提供精確 $O(1)$ 的實體區塊數。
- **支援多行程並發存取與 CAS 樂觀鎖**，避免靜默覆蓋（Lost Update）且最小化 `fcntl` 持鎖時間。

---

## 2. 現有 256B Inode 結構檢視與業界對照

### 2.1 OIFS 現況（256B，實佔 191B + 65B 保留）

參考 [src/inode.rs](../src/inode.rs) 與 [src/inode_format.rs](../src/inode_format.rs)：

| Offset | 大小 | 欄位 | 說明與檢視 |
| :--- | ---: | :--- | :--- |
| `[0]` | 1 B | `mode` | File / Directory；與其他旗標分散放置（共佔 11B） |
| `[1..9]` | 8 B | `size` | 邏輯（未壓縮）大小 |
| `[9..17]` | 8 B | `compressed_size` | 物理壓縮後大小（0 = raw） |
| `[17..25]` | 8 B | `created_at` | 建立時間（POSIX 未強制要求 `birthtime`） |
| `[25..33]` | 8 B | `modified_at` | 修改時間 |
| `[33..129]` | **96 B** | `blocks[0..12]` | 10 Direct + 1 Single + 1 Double Indirect（`12 × u64`） |
| `[129]` | 1 B | `encrypted` | 是否加密 |
| `[130..154]` | **24 B** | `encryption_nonce` | 整檔加密 nonce（未加密與 Seekable 64K 皆浪費） |
| `[154..158]` | 4 B | `filter_*` | `typesize` / `delta` / `shuffle` / `bitshuffle` |
| `[158..166]` | 8 B | `triple_indirect` | Triple Indirect 指標（與 `blocks` 合計 **104 B**，佔 54%） |
| `[166]` | 1 B | `record_version` | 單筆紀錄版本（v2 / v3 / v4 / v5） |
| `[167..171]` | 4 B | `flags` | `SEEKABLE_64K` / `LARGE_DIR` 等 |
| `[171..175]` | 4 B | `crc32c` | 硬體 CRC32C 校驗碼 |
| `[175..183]` | 8 B | `xattr_block` | POSIX xattr 4 KiB block 指標（v4 追加） |
| `[183..191]` | 8 B | `generation` | 樂觀鎖 / `SharedPageCache` 單調版本號（v5 追加） |
| `[191..256]` | **65 B** | `reserved` | 填 0 保留區（換取零搬遷加欄位能力） |

多層級 Inode 的優點在於：固定大小 $O(1)$ 定位、小檔零額外 metadata I/O、常數深度隨機存取（最壞 3 跳）、天然支援稀疏檔（`SEEK_DATA`/`SEEK_HOLE` 跳過 0 子樹），且樹高固定無分裂/再平衡，便於 Kani/Verus 形式化驗證。主要代價是超大連續檔需要較多指標塊（現有 Seekable 64K 以 `ChunkEntry` 縮減為 1/16 並以 `IndirectReadCache` + `try_for_each_phys_run` 合併讀取緩解）。

### 2.2 業界類似專案／檔案系統對照

| 專案 / FS | 定位 | Inode 大小 | 區塊定址方式 | 關鍵取捨 |
| :--- | :--- | :--- | :--- | :--- |
| **EROFS** | 唯讀容器 / Android 映像 | **32 B (Compact)** / **64 B (Extended)** | 連續 flat / extent + tail-packing | 壓縮 `mode+uid+gid`，時間戳省略或 4B |
| **SquashFS** | 唯讀單檔壓縮映像 | **變長，一般檔 ~32 B** | 檔後緊接 block size 陣列 | 僅 4B `mtime`，無預留空間 |
| **ext2 / ext3** | 經典 Unix FS | **128 B** | `15 × u32` = **60 B** | 32-bit block ID 與時間戳、4B `i_generation` |
| **ext4** | 現代 Linux FS | **256 B**（預設） | **60 B** Extent Tree root | 前 128B 相容 ext2，後 128B 補納秒時間、`crtime`、CRC32C、inline xattr |
| **Btrfs** | 現代 CoW FS | **160 B**（`btrfs_inode_item`） | **0 B 在 inode 內**（全放外部 B-Tree） | xattr 亦放外部 `XATTR_ITEM`；含 8B `generation` 與 8B `sequence` |
| **XFS (v5)** | 高效能伺服器 FS | **512 B**（預設） | 動態 B+Tree / inline extents | 犧牲空間換取小檔與小目錄零額外 I/O |
| **ZFS (dnode)** | 企業級 CoW / 加密壓縮 | **512 B** | 最多 3 個 128B Block Pointer | 自帶 256-bit checksum、加密 IV 與壓縮資訊 |
| **LittleFS** | 嵌入式單檔 / Flash FS | **無固定 Inode**（TLV log） | CTZ skip-list | 欄位全採 TLV，未用屬性 0B |
| **OIFS（現況）** | 可讀寫單檔容器 | **256 B**（實佔 191B） | `13 × u64` = **104 B** | 凍結 `[0..166)` 相容 v1/v2，尾端留 65B |

---

## 3. 64B Compact Object Descriptor 設計

### 3.1 精簡策略（5 大項目）

1. **移除 `encryption_nonce`（-24 B）**：移出 inode，改放於加密資料第 1 塊開頭（Seekable 64K 原本就在每個 chunk 頭攜帶 nonce）；未加密檔達成 0 開銷。
2. **移除 `created_at`（-8 B）**：POSIX 未強制要求 `birthtime`（若有需求可選存 xattr）。
3. **`modified_at` 改為 `u32` unsigned Unix 秒數（-4 B）**：可使用至 2106 年，精度 1 秒。
4. **零碎欄位 bit-pack 成 4B `packed_meta`（-7 B）**：整併 `version(4b)`、`mode(2b)`、`layout(2b)`、`encrypted(1b)`、`has_xattr(1b)`、`filters(6b)`、`flags(16b)`。
5. **`xattr_block` 改走外部索引（騰出 4 B 給 `allocated_blocks: u32`）**：inode 僅保留 1-bit `has_xattr`，外部索引表存 `obj_id -> xattr_block (u32)`（採「索引共用、內容塊獨立」策略，99% 無 xattr 檔案 0 額外 I/O）；騰出的 4B 改存 `allocated_blocks: u32`，提供 $O(1)$ 精確 `st_blocks` 與 `fsck` 交叉驗證。

### 3.2 64B 自然對齊佈局（32B Header + 32B Payload）

```text
Offset   Size  欄位               說明
────────────────────────────────────────────────────────────────────────
[0..4]    4 B  packed_meta        version(4b) | mode(2b) | layout(2b) |
                                  encrypted(1b) | has_xattr(1b) |
                                  filters(6b) | flags(16b)
[4..8]    4 B  crc32c             整筆 64B 硬體 CRC32C
[8..16]   8 B  size               u64 邏輯（未壓縮）大小
[16..20]  4 B  modified_at        u32 unsigned Unix epoch（至 2106 年）
[20..24]  4 B  allocated_blocks   u32 實體佔用 4 KiB 塊數（上限 16 TiB）
[24..32]  8 B  generation         u64 單調 CAS / PageCache 版本號
────────────────────────────────────────────────────────────────────────
[32..64] 32 B  data_or_addrs      依 packed_meta.layout(2b) 切換四種模式
```

### 3.3 下半部 32 Bytes 四種 `layout` 模式

| `layout` | 名稱 | 配置 | 特性與容量 |
| :---: | :--- | :--- | :--- |
| `0` | **Inline Data** | `[u8; 32]` | `<= 32 B` 小檔直接內嵌，省掉整塊 4 KiB data block 與 1 次 I/O |
| `1` | **32-bit 多層 Indirect** | `8 × u32`（`5D + 1S + 1D + 1T`） | 每 4 KiB 間接塊可放 **1,022** 個 `u32` 指標（原 `u64` 為 511 個，寬度翻倍）：Single ~4 MiB、Double ~4 GiB、Triple ~4 TiB |
| `2` | **Inline Extents** | `4 × (start: u32, count: u32)` | 4 段以內連續大檔 0 個間接塊，讀完 64B 即獲全部實體區間 |
| `3` | **Seekable 64K** | `3 × ChunkEntry(u64) + 2 × u32` | `<= 192 KiB`（3 chunk）直接 Direct，超過走 `u32` Single / Double Indirect |

### 3.4 `generation` 為何維持 8B `u64`？

- Linux 的 `i_generation`（4B `u32`）僅在 inode 被刪除重用時遞增；但 OIFS 的 `generation` 在**每次內容或屬性修改時都會 `+1`**，角色等同 Linux `i_version` / **NFSv4 `changeid`**（規範強制 64-bit）。
- 若 `u32` 用於高頻熱檔（例如每秒寫入 100,000 次），約 **11.9 小時** 就會繞回，除了 CAS ABA 問題，更危險的是讓 `SharedPageCache`（key 為 `(obj_id, generation, blk_idx)`）產生**過期快取假命中**。
- 維持 `u64` 可完全消除繞回風險，並讓整個 32B header 維持 8B 自然對齊。

### 3.5 非 Seekable 壓縮 / 加密 Payload Header

因 `allocated_blocks` 為 4 KiB 顆粒度，且 `encryption_nonce` 與 `compressed_size` 已移出 inode，非 Seekable 的整檔壓縮或加密資料建議於**第 1 個資料塊開頭**攜帶固定 header（例如 `payload_len` + 加密時的 `nonce: [u8; 24]`），以便讀取時精確切出密文與 Zstd frame 邊界。Seekable 64K 則已在 `ChunkEntry` 攜帶 `compressed_len`，不需額外改動。

### 3.6 收益與代價

- **收益**：Inode Table 空間縮為 **1/4**（每 4 KiB 塊 16 → 64 筆；100 萬檔從 256 MiB → 64 MiB）、剛好 1 條 CPU Cache Line、Level 1 byte-range lock 縮至 64B、32-bit 間接塊扇出翻倍。
- **代價**：單一映像上限 16 TiB（`u32 × 4 KiB`）、幾乎無尾端預留空間（未來冷門屬性需走 xattr 或擴充 `layout`）、無 `created_at` 且 `modified_at` 精度停在 1 秒、必須作為獨立新 `format_version`（與現有 256B v2–v5 分開解碼）。

---

## 4. 無目錄 Pattern-Aware Flat Name Index

### 4.1 移除目錄帶來的簡化

不需要階層目錄後，可徹底移除路徑逐層走訪、`DirectoryEntry`、`ODIR` 區塊校驗、`ShardedDirCache`、`INODE_FLAG_LARGE_DIR`、大目錄 Indirect Block，以及 `mkdir` / `rmdir` / 跨目錄 `rename` 的多鎖排序與 `is_ancestor_dir` 環路檢查。

### 4.2 決定性檔名拆解器

對任意不含 `/` 的檔名，永遠抽取**最後一段連續 ASCII 數字**（長度 `<= 19` 位以防 `u64` 溢位；全零或超長數字退回 Literal 表）：

```text
"Picture_xpark_1.jpg"      -> prefix="Picture_xpark_", num=1,   pad=0, suffix=".jpg"
"Picture_xpark_000042.jpg" -> prefix="Picture_xpark_", num=42,  pad=6, suffix=".jpg"
"img_2026_01_999.jpg"      -> prefix="img_2026_01_",   num=999, pad=3, suffix=".jpg"
"readme.txt" (無數字)       -> Literal（走一般前綴壓縮表）
```

保留 `pad` 寬度以精確區分 `1.jpg`、`01.jpg`、`001.jpg`，確保還原時 100% 字元無損。

### 4.3 兩層混合索引結構（Fast Path + `OIFSSST2` 通用保底）

1. **快路徑：Template + Range / 有序數值表**
   - 同一個 `(prefix, suffix, pad)` 出現 1～3 筆時先存一般表；達門檻（如 `>= 4` 或 `>= 8` 筆）後註冊 `template_id: u16`，前綴與後綴全檔僅存 1 份。
   - **連續 / 批次建立（Range Extent）**：每段 16B `{ num_start: u64, count: u32, first_obj_id: u32 }`。刪除區間內單檔（如 `500.jpg`）時可先靠 Object Bitmap tombstone 擋掉而不必立即切段。
   - **亂序 / 離散建立（Sorted Numeric Block）**：儲存 `(num, obj_id)`（或 `delta-varint`），配合記憶體 restart index 達成 $O(\log N)$ 二分搜尋。
   - **追加友善**：新增檔名若接續在既有 Range 尾端（`num == last_end + 1 && obj_id == last_obj + 1`），在 Level 2 WAL 鎖內直接 `count += 1` 即可。

2. **通用保底：借鑑 `OIFSSST2`（[src/kv/sst.rs](../src/kv/sst.rs) / `oifs-verified-sst`）**
   - 非數字 pattern（如 `tokyo_morning.jpg` / `tokyo_night.jpg`）、前導零超長字串與零星檔名，走 4 KiB block 對齊的 **Front-Coding（前綴壓縮）+ Restart Points（每 16 筆）+ 尾端 CRC32C**（可選 Bloom Filter 與 Sparse Fence Table）。
   - 直接複用既有的 Verus 驗證解碼邏輯。

### 4.4 空間估算對照（100 萬張 `Picture_xpark_1..999999.jpg`）

| 方案 | Object / Inode Table | 檔名索引 | 總 Metadata | 關鍵原因 |
| :--- | ---: | ---: | ---: | :--- |
| **OIFS 現況**（256B + 傳統目錄塊） | 256 MiB | ~42 MiB | **~298 MiB** | 每筆完整重複存前綴、數字字串與後綴 `.jpg` |
| **純 `OIFSSST2`（含 MVCC `seq_no`）** | 64 MiB | ~25 MiB | ~89 MiB | 壓掉前綴，但仍逐筆存 `seq_no`(8B)、數字 ASCII 與後綴 `.jpg` |
| **精簡 `OIFSSST2`（無 `seq_no`）** | 64 MiB | ~17 MiB | ~81 MiB | 省 `seq_no`，但後綴 `.jpg` 與數字字串仍逐筆存放 |
| **64B + Template 數值表（亂序寫入）** | 64 MiB | ~5–8 MiB | **~69–72 MiB** | 前後綴各只存 1 份，數字轉 binary 整數 |
| **64B + Template Range（連續寫入）** | 64 MiB | **< 4 KiB** | **~64 MiB** | 100 萬筆連續序號合併為單筆 16B 規則（可整表常駐記憶體） |

---

## 5. 多行程並發與樂觀鎖（OCC + `fcntl`）

### 5.1 樂觀鎖運作流程（Read → 放鎖計算 → 短暫 CAS Commit）

當多個行程同時修改同一個檔案時，樂觀鎖將「耗時的讀取與運算」完全移出鎖外：

1. **Read**：`open_read` 讀資料與當前 `generation = 5`，隨即關閉並釋放讀鎖。
2. **Compute**：在記憶體進行壓縮 / 加密 / 業務計算（完全不持有任何 `fcntl` 鎖，其他行程可並行讀寫）。
3. **Validate & Commit**：短暫取得寫鎖，檢查磁碟上目前 `current_gen` 是否仍為 `5`：
   - 若相等：原子寫入新資料並將 `generation` 遞增為 `6`。
   - 若不相等（例如另一行程已提交成 `6`）：立即回傳 `GenerationConflict{ expected: 5, found: 6 }`，不寫任何資料塊、由呼叫端決定重試或合併，徹底杜絕 Lost Update。

### 5.2 為何 Commit 瞬間仍需要 `fcntl` 鎖？

- **跨行程沒有硬體原子磁碟 CAS 指令**：在檔案系統（尤其 NFS / Lustre）上無法單一 syscall 同時完成「比對 `gen == 5`、更新 Descriptor、更新 Bitmap 與 WAL」；若無鎖保護會發生 TOCTOU 競態而毀損映像。
- **共享 Bitmap 與 WAL**：即使兩行程寫的是不同檔案，最後配置 block 與寫 WAL 仍需序列化。
- 因此實作上保留兩層短鎖：
  - **Level 1**：64B Object Descriptor slot 的 `fcntl` byte-range lock（避免同檔併發衝突）。
  - **Level 2**：Bitmap + WAL + 索引尾端更新的短暫 `fcntl` lock（微秒～毫秒級）。
- 外部 Xattr 索引採「**索引共用、內容塊獨立**」：只有 `has_xattr` 在 `0 <-> 1` 轉換或刪檔時才動用共用索引（此時本就持有 Level 2 鎖）；更新既有 xattr 僅需 Level 1 鎖。

---

## 6. 待決設計問題（Open Questions）

1. **`layout = 2`（Inline 4-Extent）溢位策略**：當檔案碎片超過 4 段時，要自動轉為 `layout = 1`（32-bit 多層 Indirect）還是引入獨立的 Extent B+Tree 節點？
2. **Template 自動晉升門檻與刪除回收策略**：
   - 同 `(prefix, suffix, pad)` 出現幾筆（4 / 8 / 16）後才註冊 `template_id`？
   - Range Extent 內被刪除的 tombstone 洞率達到多少比例時，才觸發區間拆分或 compaction？
3. **外部 Xattr 索引表的實體結構**：採用稀疏 `obj_id -> xattr_block (u32)` 分頁表，還是 Sharded On-Disk Hash Table（減少不同行程首次設 xattr 時的索引競爭）？
4. **非 Seekable 壓縮 / 加密 Payload Header 統一編碼**：需明確定義第 1 塊開頭的 magic、version、`payload_len`、`nonce` 欄位長度與 CRC32C 覆蓋範圍，並評估是否與 `ChunkEntry` 共享工具函式。
