//! Protocol integration tests for OIFS Pure-Rust Local NFSv3 Server (`src/nfs.rs`).
//!
//! Exercises ONC RPC v2 TCP record marking, XDR encoding/decoding, MOUNT v3, all 18 NFS v3
//! procedures, multi-page `READDIR`/`READDIRPLUS` pagination (>200 entries), read-only
//! byte-for-byte immutability, `Mmap`/`FileIo`/Journaled/Encrypted parity, and malformed
//! frame fuzzing.

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;

use oifs::disk::{CompressionMode, DiskManager};
use oifs::nfs::{
    ACCESS3_DELETE, ACCESS3_EXECUTE, ACCESS3_EXTEND, ACCESS3_LOOKUP, ACCESS3_MODIFY, ACCESS3_READ,
    CREATE_EXCLUSIVE, CREATE_GUARDED, CREATE_UNCHECKED, FILE_SYNC, MNT3_OK, MNT3ERR_NOENT,
    MNTPROC3_DUMP, MNTPROC3_EXPORT, MNTPROC3_MNT, MNTPROC3_NULL, MNTPROC3_UMNT, MNTPROC3_UMNTALL,
    MOUNT_PROGRAM, MOUNT_VERSION_3, NFS_FILE_HANDLE_LEN, NFS_MAX_FRAME_LEN, NFS_PROGRAM,
    NFS_VERSION_3, NFS3_OK, NFS3ERR_EXIST, NFS3ERR_ISDIR, NFS3ERR_NOENT, NFS3ERR_NOTDIR,
    NFS3ERR_NOTEMPTY, NFS3ERR_NOTSUPP, NFS3ERR_NOT_SYNC, NFS3ERR_ROFS, NFS3ERR_STALE, NFSPROC3_ACCESS,
    NFSPROC3_COMMIT, NFSPROC3_CREATE, NFSPROC3_FSINFO, NFSPROC3_FSSTAT, NFSPROC3_GETATTR,
    NFSPROC3_LINK, NFSPROC3_LOOKUP, NFSPROC3_MKDIR, NFSPROC3_MKNOD, NFSPROC3_NULL,
    NFSPROC3_PATHCONF, NFSPROC3_READ, NFSPROC3_READDIR, NFSPROC3_READDIRPLUS, NFSPROC3_READLINK,
    NFSPROC3_REMOVE, NFSPROC3_RENAME, NFSPROC3_RMDIR, NFSPROC3_SETATTR, NFSPROC3_SYMLINK,
    NFSPROC3_WRITE, NfsFileHandle, NfsMountOptions, OifsNfsFs, OifsNfsServer, RPC_ACCEPT_SUCCESS,
    RPC_AUTH_NONE, RPC_AUTH_SYS, RPC_MSG_CALL, RPC_MSG_REPLY, RPC_REPLY_MSG_ACCEPTED,
    RPC_VERSION_2, UNSTABLE, XdrReader, XdrWriter, read_rpc_record, write_rpc_record,
};
use oifs::storage::StorageMode;
use tempfile::tempdir;

fn build_auth_sys_cred(uid: u32, gid: u32) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(32);
    w.write_u32(0); // stamp
    w.write_string("localhost");
    w.write_u32(uid);
    w.write_u32(gid);
    w.write_u32(0); // aux gids
    w.into_bytes()
}

fn build_rpc_call(xid: u32, prog: u32, vers: u32, proc_num: u32, args: &[u8]) -> Vec<u8> {
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let cred = build_auth_sys_cred(uid, gid);
    let mut w = XdrWriter::with_capacity(64 + cred.len() + args.len());
    w.write_u32(xid);
    w.write_u32(RPC_MSG_CALL);
    w.write_u32(RPC_VERSION_2);
    w.write_u32(prog);
    w.write_u32(vers);
    w.write_u32(proc_num);
    // cred: AUTH_SYS matching effective UID/GID
    w.write_u32(RPC_AUTH_SYS);
    w.write_opaque(&cred);
    // verf: AUTH_NONE
    w.write_u32(RPC_AUTH_NONE);
    w.write_u32(0);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(args);
    bytes
}

fn build_rpc_call_auth_none(
    xid: u32,
    prog: u32,
    vers: u32,
    proc_num: u32,
    args: &[u8],
) -> Vec<u8> {
    let mut w = XdrWriter::with_capacity(48 + args.len());
    w.write_u32(xid);
    w.write_u32(RPC_MSG_CALL);
    w.write_u32(RPC_VERSION_2);
    w.write_u32(prog);
    w.write_u32(vers);
    w.write_u32(proc_num);
    w.write_u32(RPC_AUTH_NONE);
    w.write_u32(0);
    w.write_u32(RPC_AUTH_NONE);
    w.write_u32(0);
    let mut bytes = w.into_bytes();
    bytes.extend_from_slice(args);
    bytes
}

fn rpc_roundtrip(
    stream: &mut TcpStream,
    xid: u32,
    prog: u32,
    vers: u32,
    proc_num: u32,
    args: &[u8],
) -> Vec<u8> {
    let call = build_rpc_call(xid, prog, vers, proc_num, args);
    write_rpc_record(stream, &call).expect("write RPC call");
    let reply = read_rpc_record(stream)
        .expect("read RPC reply")
        .expect("non-EOF RPC reply");

    let mut r = XdrReader::new(&reply);
    assert_eq!(r.read_u32(), Some(xid));
    assert_eq!(r.read_u32(), Some(RPC_MSG_REPLY));
    assert_eq!(r.read_u32(), Some(RPC_REPLY_MSG_ACCEPTED));
    let _verf_flavor = r.read_u32().unwrap();
    let _verf_body = r.read_opaque(400).unwrap();
    assert_eq!(r.read_u32(), Some(RPC_ACCEPT_SUCCESS));
    reply[r.position()..].to_vec()
}

fn write_empty_sattr3(w: &mut XdrWriter, set_size: Option<u64>) {
    w.write_bool(false); // mode
    w.write_bool(false); // uid
    w.write_bool(false); // gid
    if let Some(sz) = set_size {
        w.write_bool(true);
        w.write_u64(sz);
    } else {
        w.write_bool(false);
    }
    w.write_u32(0); // atime: DONT_CHANGE
    w.write_u32(0); // mtime: DONT_CHANGE
}

fn skip_fattr3(r: &mut XdrReader<'_>) {
    // fattr3 is 21 u32-equivalent words = 84 bytes
    let _ = r.read_fixed_opaque(84).expect("valid fattr3");
}

fn skip_post_op_attr(r: &mut XdrReader<'_>) -> bool {
    let present = r.read_bool().expect("post_op_attr present flag");
    if present {
        skip_fattr3(r);
    }
    present
}

fn skip_wcc_data(r: &mut XdrReader<'_>) {
    if r.read_bool().expect("wcc pre flag") {
        let _ = r.read_fixed_opaque(24).expect("wcc_attr");
    }
    let _ = skip_post_op_attr(r);
}

fn mount_root_via_tcp(stream: &mut TcpStream) -> Vec<u8> {
    let mut args = XdrWriter::new();
    args.write_string("/");
    let body = rpc_roundtrip(
        stream,
        10,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        &args.into_bytes(),
    );
    let mut r = XdrReader::new(&body);
    assert_eq!(r.read_u32(), Some(MNT3_OK));
    let fh = r.read_opaque(64).unwrap().to_vec();
    assert_eq!(fh.len(), NFS_FILE_HANDLE_LEN);
    let n_flavors = r.read_u32().unwrap();
    assert!(n_flavors >= 1);
    fh
}

#[test]
fn test_nfs_mount_and_all_v3_procedures_over_tcp() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_full.img");
    let dm = Arc::new(DiskManager::open_journaled(&img, 16 * 1024 * 1024).unwrap());
    let mut server = OifsNfsServer::bind(Arc::clone(&dm), NfsMountOptions::default()).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();

    // 1. MOUNT v3: NULL, EXPORT, DUMP, bad MNT, good MNT
    let _ = rpc_roundtrip(
        &mut stream,
        1,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_NULL,
        &[],
    );
    let exp = rpc_roundtrip(
        &mut stream,
        2,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_EXPORT,
        &[],
    );
    let mut er = XdrReader::new(&exp);
    assert_eq!(er.read_bool(), Some(true));
    assert_eq!(er.read_string(64), Some("/"));
    let _ = rpc_roundtrip(
        &mut stream,
        3,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_DUMP,
        &[],
    );

    let mut bad_mnt = XdrWriter::new();
    bad_mnt.write_string("/nonexistent");
    let bad_body = rpc_roundtrip(
        &mut stream,
        4,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        &bad_mnt.into_bytes(),
    );
    assert_eq!(XdrReader::new(&bad_body).read_u32(), Some(MNT3ERR_NOENT));

    let root_fh = mount_root_via_tcp(&mut stream);

    // 2. NFS NULL, GETATTR, FSSTAT, FSINFO, PATHCONF, ACCESS
    let _ = rpc_roundtrip(
        &mut stream,
        11,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_NULL,
        &[],
    );

    let mut fh_arg = XdrWriter::new();
    fh_arg.write_opaque(&root_fh);
    let fh_arg_bytes = fh_arg.into_bytes();

    let ga = rpc_roundtrip(
        &mut stream,
        12,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        &fh_arg_bytes,
    );
    let mut r = XdrReader::new(&ga);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    assert_eq!(r.read_u32(), Some(2)); // NF3DIR

    let fsstat = rpc_roundtrip(
        &mut stream,
        13,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_FSSTAT,
        &fh_arg_bytes,
    );
    let mut r = XdrReader::new(&fsstat);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    assert!(skip_post_op_attr(&mut r));
    let tbytes = r.read_u64().unwrap();
    let fbytes = r.read_u64().unwrap();
    assert!(tbytes > 0 && fbytes > 0);

    let fsinfo = rpc_roundtrip(
        &mut stream,
        14,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_FSINFO,
        &fh_arg_bytes,
    );
    assert_eq!(XdrReader::new(&fsinfo).read_u32(), Some(NFS3_OK));

    let pc = rpc_roundtrip(
        &mut stream,
        15,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_PATHCONF,
        &fh_arg_bytes,
    );
    assert_eq!(XdrReader::new(&pc).read_u32(), Some(NFS3_OK));

    let mut acc_arg = XdrWriter::new();
    acc_arg.write_opaque(&root_fh);
    acc_arg.write_u32(
        ACCESS3_READ
            | ACCESS3_LOOKUP
            | ACCESS3_MODIFY
            | ACCESS3_EXTEND
            | ACCESS3_DELETE
            | ACCESS3_EXECUTE,
    );
    let acc = rpc_roundtrip(
        &mut stream,
        16,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_ACCESS,
        &acc_arg.into_bytes(),
    );
    let mut r = XdrReader::new(&acc);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_post_op_attr(&mut r);
    assert_eq!(
        r.read_u32(),
        Some(
            ACCESS3_READ
                | ACCESS3_LOOKUP
                | ACCESS3_MODIFY
                | ACCESS3_EXTEND
                | ACCESS3_DELETE
                | ACCESS3_EXECUTE
        )
    );

    // 3. MKDIR "docs" + CREATE (GUARDED / EXCLUSIVE / UNCHECKED)
    let mut mk = XdrWriter::new();
    mk.write_opaque(&root_fh);
    mk.write_string("docs");
    write_empty_sattr3(&mut mk, None);
    let mk_res = rpc_roundtrip(
        &mut stream,
        17,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_MKDIR,
        &mk.into_bytes(),
    );
    let mut r = XdrReader::new(&mk_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    assert_eq!(r.read_bool(), Some(true));
    let docs_fh = r.read_opaque(64).unwrap().to_vec();

    // CREATE GUARDED "hello.txt"
    let mut cr = XdrWriter::new();
    cr.write_opaque(&docs_fh);
    cr.write_string("hello.txt");
    cr.write_u32(CREATE_GUARDED);
    write_empty_sattr3(&mut cr, None);
    let cr_res = rpc_roundtrip(
        &mut stream,
        18,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &cr.into_bytes(),
    );
    let mut r = XdrReader::new(&cr_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    assert_eq!(r.read_bool(), Some(true));
    let file_fh = r.read_opaque(64).unwrap().to_vec();

    // Duplicate GUARDED create -> NFS3ERR_EXIST
    let mut cr_dup = XdrWriter::new();
    cr_dup.write_opaque(&docs_fh);
    cr_dup.write_string("hello.txt");
    cr_dup.write_u32(CREATE_GUARDED);
    write_empty_sattr3(&mut cr_dup, None);
    let cr_dup_res = rpc_roundtrip(
        &mut stream,
        19,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &cr_dup.into_bytes(),
    );
    assert_eq!(XdrReader::new(&cr_dup_res).read_u32(), Some(NFS3ERR_EXIST));

    // CREATE EXCLUSIVE "excl.txt"
    let mut cr_ex = XdrWriter::new();
    cr_ex.write_opaque(&docs_fh);
    cr_ex.write_string("excl.txt");
    cr_ex.write_u32(CREATE_EXCLUSIVE);
    cr_ex.write_fixed_opaque(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let cr_ex_res = rpc_roundtrip(
        &mut stream,
        20,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &cr_ex.into_bytes(),
    );
    assert_eq!(XdrReader::new(&cr_ex_res).read_u32(), Some(NFS3_OK));

    // 4. WRITE (UNSTABLE + FILE_SYNC), COMMIT, READ, SETATTR truncate
    let payload = b"Hello OIFS NFSv3 world!";
    let mut wr = XdrWriter::new();
    wr.write_opaque(&file_fh);
    wr.write_u64(0);
    wr.write_u32(payload.len() as u32);
    wr.write_u32(UNSTABLE);
    wr.write_opaque(payload);
    let wr_res = rpc_roundtrip(
        &mut stream,
        21,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_WRITE,
        &wr.into_bytes(),
    );
    let mut r = XdrReader::new(&wr_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_wcc_data(&mut r);
    assert_eq!(r.read_u32(), Some(payload.len() as u32));
    assert_eq!(r.read_u32(), Some(UNSTABLE));

    let mut cm = XdrWriter::new();
    cm.write_opaque(&file_fh);
    cm.write_u64(0);
    cm.write_u32(0);
    let cm_res = rpc_roundtrip(
        &mut stream,
        22,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_COMMIT,
        &cm.into_bytes(),
    );
    assert_eq!(XdrReader::new(&cm_res).read_u32(), Some(NFS3_OK));

    let mut rd = XdrWriter::new();
    rd.write_opaque(&file_fh);
    rd.write_u64(0);
    rd.write_u32(4096);
    let rd_bytes = rd.into_bytes();
    let rd_res = rpc_roundtrip(
        &mut stream,
        23,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_READ,
        &rd_bytes,
    );
    let mut r = XdrReader::new(&rd_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_post_op_attr(&mut r);
    assert_eq!(r.read_u32(), Some(payload.len() as u32));
    assert_eq!(r.read_bool(), Some(true)); // eof
    assert_eq!(r.read_opaque(4096), Some(payload.as_slice()));

    // SETATTR truncate to 5 bytes
    let mut sa = XdrWriter::new();
    sa.write_opaque(&file_fh);
    write_empty_sattr3(&mut sa, Some(5));
    sa.write_bool(false); // guard
    let sa_res = rpc_roundtrip(
        &mut stream,
        24,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_SETATTR,
        &sa.into_bytes(),
    );
    assert_eq!(XdrReader::new(&sa_res).read_u32(), Some(NFS3_OK));

    let rd_res2 = rpc_roundtrip(
        &mut stream,
        25,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_READ,
        &rd_bytes,
    );
    let mut r = XdrReader::new(&rd_res2);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_post_op_attr(&mut r);
    assert_eq!(r.read_u32(), Some(5));
    assert_eq!(r.read_bool(), Some(true));
    assert_eq!(r.read_opaque(4096), Some(&b"Hello"[..]));

    // 5. LOOKUP Unicode NFD -> NFC + macOS metadata filtering + ".."
    // Create file with NFC "café.txt" (U+00E9) and look up with NFD "cafe\u{0301}.txt"
    let mut cr_uni = XdrWriter::new();
    cr_uni.write_opaque(&docs_fh);
    cr_uni.write_string("caf\u{00e9}.txt");
    cr_uni.write_u32(CREATE_UNCHECKED);
    write_empty_sattr3(&mut cr_uni, None);
    let _ = rpc_roundtrip(
        &mut stream,
        26,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &cr_uni.into_bytes(),
    );

    let mut lk_nfd = XdrWriter::new();
    lk_nfd.write_opaque(&docs_fh);
    lk_nfd.write_string("cafe\u{0301}.txt");
    let lk_res = rpc_roundtrip(
        &mut stream,
        27,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &lk_nfd.into_bytes(),
    );
    assert_eq!(XdrReader::new(&lk_res).read_u32(), Some(NFS3_OK));

    let mut lk_meta = XdrWriter::new();
    lk_meta.write_opaque(&docs_fh);
    lk_meta.write_string("._hello.txt");
    let lk_meta_res = rpc_roundtrip(
        &mut stream,
        28,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &lk_meta.into_bytes(),
    );
    assert_eq!(XdrReader::new(&lk_meta_res).read_u32(), Some(NFS3ERR_NOENT));

    let mut lk_dotdot = XdrWriter::new();
    lk_dotdot.write_opaque(&docs_fh);
    lk_dotdot.write_string("..");
    let lk_dd_res = rpc_roundtrip(
        &mut stream,
        29,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &lk_dotdot.into_bytes(),
    );
    let mut r = XdrReader::new(&lk_dd_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    assert_eq!(r.read_opaque(64), Some(root_fh.as_slice()));

    // 6. Atomic RENAME across directories ("docs/hello.txt" -> "/moved.txt")
    let mut rn = XdrWriter::new();
    rn.write_opaque(&docs_fh);
    rn.write_string("hello.txt");
    rn.write_opaque(&root_fh);
    rn.write_string("moved.txt");
    let rn_res = rpc_roundtrip(
        &mut stream,
        30,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_RENAME,
        &rn.into_bytes(),
    );
    assert_eq!(XdrReader::new(&rn_res).read_u32(), Some(NFS3_OK));

    // Verify moved.txt exists at root and has "Hello"
    let moved_ino = dm.lookup(0, "moved.txt").unwrap();
    assert_eq!(dm.read_data(moved_ino).unwrap(), b"Hello");

    // 7. REMOVE directory fails with ISDIR; RMDIR non-empty fails with NOTEMPTY; RMDIR file fails with NOTDIR
    let mut rm_dir_as_file = XdrWriter::new();
    rm_dir_as_file.write_opaque(&root_fh);
    rm_dir_as_file.write_string("docs");
    let res = rpc_roundtrip(
        &mut stream,
        31,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_REMOVE,
        &rm_dir_as_file.into_bytes(),
    );
    assert_eq!(XdrReader::new(&res).read_u32(), Some(NFS3ERR_ISDIR));

    let mut rmdir_nonempty = XdrWriter::new();
    rmdir_nonempty.write_opaque(&root_fh);
    rmdir_nonempty.write_string("docs");
    let res = rpc_roundtrip(
        &mut stream,
        32,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_RMDIR,
        &rmdir_nonempty.into_bytes(),
    );
    assert_eq!(XdrReader::new(&res).read_u32(), Some(NFS3ERR_NOTEMPTY));

    let mut rmdir_file = XdrWriter::new();
    rmdir_file.write_opaque(&root_fh);
    rmdir_file.write_string("moved.txt");
    let res = rpc_roundtrip(
        &mut stream,
        33,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_RMDIR,
        &rmdir_file.into_bytes(),
    );
    assert_eq!(XdrReader::new(&res).read_u32(), Some(NFS3ERR_NOTDIR));

    // Remove remaining files in docs, then RMDIR docs succeeds
    for f in ["excl.txt", "caf\u{00e9}.txt"] {
        let mut rm = XdrWriter::new();
        rm.write_opaque(&docs_fh);
        rm.write_string(f);
        let res = rpc_roundtrip(
            &mut stream,
            34,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_REMOVE,
            &rm.into_bytes(),
        );
        assert_eq!(XdrReader::new(&res).read_u32(), Some(NFS3_OK));
    }
    let mut rmdir_ok = XdrWriter::new();
    rmdir_ok.write_opaque(&root_fh);
    rmdir_ok.write_string("docs");
    let res = rpc_roundtrip(
        &mut stream,
        35,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_RMDIR,
        &rmdir_ok.into_bytes(),
    );
    assert_eq!(XdrReader::new(&res).read_u32(), Some(NFS3_OK));

    // 8. Unsupported procedures return NFS3ERR_NOTSUPP cleanly
    for proc_num in [
        NFSPROC3_READLINK,
        NFSPROC3_SYMLINK,
        NFSPROC3_MKNOD,
        NFSPROC3_LINK,
    ] {
        let res = rpc_roundtrip(
            &mut stream,
            40 + proc_num,
            NFS_PROGRAM,
            NFS_VERSION_3,
            proc_num,
            &[],
        );
        assert_eq!(XdrReader::new(&res).read_u32(), Some(NFS3ERR_NOTSUPP));
    }

    // 9. Stale generation handle returns NFS3ERR_STALE
    let stale_fh = NfsFileHandle::new(server.fs().fs_generation() ^ 0xFFFF, 0).to_bytes();
    let mut st = XdrWriter::new();
    st.write_opaque(&stale_fh);
    let st_res = rpc_roundtrip(
        &mut stream,
        50,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        &st.into_bytes(),
    );
    assert_eq!(XdrReader::new(&st_res).read_u32(), Some(NFS3ERR_STALE));

    // 10. UMNT & UMNTALL
    let mut um = XdrWriter::new();
    um.write_string("/");
    let _ = rpc_roundtrip(
        &mut stream,
        60,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_UMNT,
        &um.into_bytes(),
    );
    let _ = rpc_roundtrip(
        &mut stream,
        61,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_UMNTALL,
        &[],
    );

    drop(stream);
    server.stop();
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_nfs_readdir_and_readdirplus_pagination_over_220_entries() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_many.img");
    let dm = Arc::new(DiskManager::open(&img, 16 * 1024 * 1024).unwrap());

    for i in 0..220 {
        dm.create_file(0, &format!("entry_{i:04}.txt")).unwrap();
    }

    let mut server = OifsNfsServer::bind(Arc::clone(&dm), NfsMountOptions::default()).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
    let root_fh = mount_root_via_tcp(&mut stream);

    // 1. Multi-page READDIR with small 512-byte budget
    let mut collected_rd = Vec::new();
    let mut cookie = 0u64;
    let mut pages = 0usize;
    loop {
        let mut args = XdrWriter::new();
        args.write_opaque(&root_fh);
        args.write_u64(cookie);
        args.write_fixed_opaque(&[0u8; 8]);
        args.write_u32(512);
        let body = rpc_roundtrip(
            &mut stream,
            100 + pages as u32,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_READDIR,
            &args.into_bytes(),
        );
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32(), Some(NFS3_OK));
        skip_post_op_attr(&mut r);
        let _verf = r.read_fixed_opaque(8).unwrap();
        while r.read_bool().unwrap() {
            let fileid = r.read_u64().unwrap();
            assert!(fileid >= 1, "NFS fileid must never be 0");
            let name = r.read_string(256).unwrap().to_string();
            cookie = r.read_u64().unwrap();
            collected_rd.push(name);
        }
        let eof = r.read_bool().unwrap();
        pages += 1;
        assert!(pages < 200, "READDIR pagination loop did not terminate");
        if eof {
            break;
        }
    }
    assert!(
        pages > 5,
        "Expected multi-page READDIR pagination, got {pages} pages"
    );
    assert_eq!(collected_rd.len(), 222); // "." + ".." + 220 files

    // 2. Multi-page READDIRPLUS with small 1024-byte maxcount budget
    let mut collected_plus = Vec::new();
    let mut cookie = 0u64;
    let mut plus_pages = 0usize;
    loop {
        let mut args = XdrWriter::new();
        args.write_opaque(&root_fh);
        args.write_u64(cookie);
        args.write_fixed_opaque(&[0u8; 8]);
        args.write_u32(512); // dircount
        args.write_u32(1024); // maxcount
        let body = rpc_roundtrip(
            &mut stream,
            500 + plus_pages as u32,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_READDIRPLUS,
            &args.into_bytes(),
        );
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32(), Some(NFS3_OK));
        skip_post_op_attr(&mut r);
        let _verf = r.read_fixed_opaque(8).unwrap();
        while r.read_bool().unwrap() {
            let fileid = r.read_u64().unwrap();
            assert!(fileid >= 1);
            let name = r.read_string(256).unwrap().to_string();
            cookie = r.read_u64().unwrap();
            assert!(skip_post_op_attr(&mut r));
            assert_eq!(r.read_bool(), Some(true));
            let fh = r.read_opaque(64).unwrap();
            assert_eq!(fh.len(), NFS_FILE_HANDLE_LEN);
            collected_plus.push(name);
        }
        let eof = r.read_bool().unwrap();
        plus_pages += 1;
        assert!(plus_pages < 200);
        if eof {
            break;
        }
    }
    assert!(
        plus_pages > 15,
        "Expected multi-page READDIRPLUS, got {plus_pages} pages"
    );
    assert_eq!(collected_plus, collected_rd);

    drop(stream);
    server.stop();
}

#[test]
fn test_nfs_read_only_enforces_rofs_and_byte_immutability() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_ro.img");
    {
        let dm = DiskManager::open_journaled(&img, 8 * 1024 * 1024).unwrap();
        dm.create_file_with_data(0, "fixed.txt", b"immutable data", CompressionMode::Auto)
            .unwrap();
        dm.flush().unwrap();
    }
    let before = std::fs::read(&img).unwrap();

    let ro_dm = Arc::new(DiskManager::open_read_only(&img).unwrap());
    let mut server = OifsNfsServer::bind(
        Arc::clone(&ro_dm),
        NfsMountOptions {
            read_only: true,
            ..NfsMountOptions::default()
        },
    )
    .unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
    let root_fh = mount_root_via_tcp(&mut stream);

    // Lookup and READ succeed
    let mut lk = XdrWriter::new();
    lk.write_opaque(&root_fh);
    lk.write_string("fixed.txt");
    let lk_res = rpc_roundtrip(
        &mut stream,
        1,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &lk.into_bytes(),
    );
    let mut r = XdrReader::new(&lk_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    let file_fh = r.read_opaque(64).unwrap().to_vec();

    let mut rd = XdrWriter::new();
    rd.write_opaque(&file_fh);
    rd.write_u64(0);
    rd.write_u32(64);
    let rd_res = rpc_roundtrip(
        &mut stream,
        2,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_READ,
        &rd.into_bytes(),
    );
    let mut r = XdrReader::new(&rd_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_post_op_attr(&mut r);
    assert_eq!(r.read_u32(), Some(14));
    assert_eq!(r.read_bool(), Some(true));
    assert_eq!(r.read_opaque(64), Some(&b"immutable data"[..]));

    // ACCESS masks off MODIFY/EXTEND/DELETE
    let mut acc = XdrWriter::new();
    acc.write_opaque(&root_fh);
    acc.write_u32(ACCESS3_READ | ACCESS3_LOOKUP | ACCESS3_MODIFY | ACCESS3_EXTEND | ACCESS3_DELETE);
    let acc_res = rpc_roundtrip(
        &mut stream,
        3,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_ACCESS,
        &acc.into_bytes(),
    );
    let mut r = XdrReader::new(&acc_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_post_op_attr(&mut r);
    assert_eq!(r.read_u32(), Some(ACCESS3_READ | ACCESS3_LOOKUP));

    // Every mutating proc returns NFS3ERR_ROFS
    let mut wr = XdrWriter::new();
    wr.write_opaque(&file_fh);
    wr.write_u64(0);
    wr.write_u32(4);
    wr.write_u32(FILE_SYNC);
    wr.write_opaque(b"hack");
    assert_eq!(
        XdrReader::new(&rpc_roundtrip(
            &mut stream,
            4,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_WRITE,
            &wr.into_bytes()
        ))
        .read_u32(),
        Some(NFS3ERR_ROFS)
    );

    let mut cr = XdrWriter::new();
    cr.write_opaque(&root_fh);
    cr.write_string("new.txt");
    cr.write_u32(CREATE_UNCHECKED);
    write_empty_sattr3(&mut cr, None);
    assert_eq!(
        XdrReader::new(&rpc_roundtrip(
            &mut stream,
            5,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_CREATE,
            &cr.into_bytes()
        ))
        .read_u32(),
        Some(NFS3ERR_ROFS)
    );

    let mut mk = XdrWriter::new();
    mk.write_opaque(&root_fh);
    mk.write_string("dir");
    write_empty_sattr3(&mut mk, None);
    assert_eq!(
        XdrReader::new(&rpc_roundtrip(
            &mut stream,
            6,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_MKDIR,
            &mk.into_bytes()
        ))
        .read_u32(),
        Some(NFS3ERR_ROFS)
    );

    let mut rm = XdrWriter::new();
    rm.write_opaque(&root_fh);
    rm.write_string("fixed.txt");
    assert_eq!(
        XdrReader::new(&rpc_roundtrip(
            &mut stream,
            7,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_REMOVE,
            &rm.into_bytes()
        ))
        .read_u32(),
        Some(NFS3ERR_ROFS)
    );

    let mut rn = XdrWriter::new();
    rn.write_opaque(&root_fh);
    rn.write_string("fixed.txt");
    rn.write_opaque(&root_fh);
    rn.write_string("other.txt");
    assert_eq!(
        XdrReader::new(&rpc_roundtrip(
            &mut stream,
            8,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_RENAME,
            &rn.into_bytes()
        ))
        .read_u32(),
        Some(NFS3ERR_ROFS)
    );

    let mut sa = XdrWriter::new();
    sa.write_opaque(&file_fh);
    write_empty_sattr3(&mut sa, Some(0));
    sa.write_bool(false);
    assert_eq!(
        XdrReader::new(&rpc_roundtrip(
            &mut stream,
            9,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_SETATTR,
            &sa.into_bytes()
        ))
        .read_u32(),
        Some(NFS3ERR_ROFS)
    );

    drop(stream);
    server.stop();
    drop(ro_dm);

    let after = std::fs::read(&img).unwrap();
    assert_eq!(
        before, after,
        "Read-only NFS mount must be 100% byte-for-byte immutable"
    );
}

#[test]
fn test_nfs_file_io_and_encrypted_parity_plus_malformed_fuzzing() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_enc_fileio.img");
    let dm = Arc::new(
        DiskManager::open_with_options(
            &img,
            16 * 1024 * 1024,
            Some("nfs-secret-pass"),
            true,
            StorageMode::FileIo,
        )
        .unwrap(),
    );

    let fs = OifsNfsFs::from_arc(Arc::clone(&dm), NfsMountOptions::default());

    // Malformed / truncated / garbage frames must never panic
    for bad in [
        &[][..],
        &[0x01][..],
        &[0xFF; 4][..],
        &[0x00; 24][..],
        &[0xFF; 64][..],
        &build_rpc_call(7, NFS_PROGRAM, NFS_VERSION_3, NFSPROC3_WRITE, &[0xAA; 12])[..],
        &build_rpc_call(8, NFS_PROGRAM, 99, NFSPROC3_NULL, &[])[..],
        &build_rpc_call(9, 999999, 1, 0, &[])[..],
    ] {
        let reply = fs.dispatch_rpc(bad);
        assert!(reply.len() >= 16);
    }

    // Multi-fragment TCP record reassembly + encrypted FileIo read/write roundtrip
    let mut server = OifsNfsServer::bind(Arc::clone(&dm), NfsMountOptions::default()).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
    let root_fh = mount_root_via_tcp(&mut stream);

    // Send a CREATE RPC split across 2 TCP record-marking fragments!
    let mut cr = XdrWriter::new();
    cr.write_opaque(&root_fh);
    cr.write_string("secret.bin");
    cr.write_u32(CREATE_GUARDED);
    write_empty_sattr3(&mut cr, None);
    let call = build_rpc_call(
        77,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_CREATE,
        &cr.into_bytes(),
    );
    let mid = call.len() / 2;
    let frag1_hdr = (mid as u32).to_be_bytes(); // bit 31 = 0 (more fragments)
    let frag2_hdr = (0x8000_0000u32 | ((call.len() - mid) as u32)).to_be_bytes();
    stream.write_all(&frag1_hdr).unwrap();
    stream.write_all(&call[..mid]).unwrap();
    stream.write_all(&frag2_hdr).unwrap();
    stream.write_all(&call[mid..]).unwrap();
    stream.flush().unwrap();

    let reply = read_rpc_record(&mut stream).unwrap().unwrap();
    let mut r = XdrReader::new(&reply);
    assert_eq!(r.read_u32(), Some(77));
    assert_eq!(r.read_u32(), Some(RPC_MSG_REPLY));
    assert_eq!(r.read_u32(), Some(RPC_REPLY_MSG_ACCEPTED));
    let _ = r.read_u32();
    let _ = r.read_opaque(400);
    assert_eq!(r.read_u32(), Some(RPC_ACCEPT_SUCCESS));
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    assert_eq!(r.read_bool(), Some(true));
    let secret_fh = r.read_opaque(64).unwrap().to_vec();

    // Write & read 64 KiB encrypted payload over FileIo
    let data: Vec<u8> = (0usize..65536).map(|i| (i * 29 % 251) as u8).collect();
    let mut wr = XdrWriter::new();
    wr.write_opaque(&secret_fh);
    wr.write_u64(0);
    wr.write_u32(data.len() as u32);
    wr.write_u32(FILE_SYNC);
    wr.write_opaque(&data);
    let wr_res = rpc_roundtrip(
        &mut stream,
        78,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_WRITE,
        &wr.into_bytes(),
    );
    assert_eq!(XdrReader::new(&wr_res).read_u32(), Some(NFS3_OK));

    let mut rd = XdrWriter::new();
    rd.write_opaque(&secret_fh);
    rd.write_u64(0);
    rd.write_u32(data.len() as u32);
    let rd_res = rpc_roundtrip(
        &mut stream,
        79,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_READ,
        &rd.into_bytes(),
    );
    let mut r = XdrReader::new(&rd_res);
    assert_eq!(r.read_u32(), Some(NFS3_OK));
    skip_post_op_attr(&mut r);
    assert_eq!(r.read_u32(), Some(data.len() as u32));
    assert_eq!(r.read_bool(), Some(true));
    assert_eq!(r.read_opaque(128 * 1024), Some(data.as_slice()));

    // Oversized fragment header (> NFS_MAX_FRAME_LEN) closes connection safely without OOM
    let huge_hdr = (0x8000_0000u32 | ((NFS_MAX_FRAME_LEN as u32) + 4096)).to_be_bytes();
    let _ = stream.write_all(&huge_hdr);
    let _ = stream.flush();
    assert!(read_rpc_record(&mut stream).unwrap_or(None).is_none());

    drop(stream);
    server.stop();
    assert!(dm.verify_integrity().unwrap().is_clean);
}

#[test]
fn test_nfs_fsstat_reports_accurate_inode_counts_across_modes() {
    let dir = tempdir().unwrap();

    for mode in [StorageMode::Mmap, StorageMode::FileIo] {
        let img = dir.path().join(format!("nfs_fsstat_{mode:?}.img"));
        let dm = Arc::new(DiskManager::open_with_storage_mode(&img, 8 * 1024 * 1024, mode).unwrap());
        let mut server = OifsNfsServer::bind(Arc::clone(&dm), NfsMountOptions::default()).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        let root_fh = mount_root_via_tcp(&mut stream);

        let query_fsstat = |stream: &mut TcpStream, xid: u32| -> (u64, u64, u64) {
            let mut arg = XdrWriter::new();
            arg.write_opaque(&root_fh);
            let res = rpc_roundtrip(
                stream,
                xid,
                NFS_PROGRAM,
                NFS_VERSION_3,
                NFSPROC3_FSSTAT,
                &arg.into_bytes(),
            );
            let mut r = XdrReader::new(&res);
            assert_eq!(r.read_u32(), Some(NFS3_OK));
            skip_post_op_attr(&mut r);
            let _tbytes = r.read_u64().unwrap();
            let _fbytes = r.read_u64().unwrap();
            let _abytes = r.read_u64().unwrap();
            let tfiles = r.read_u64().unwrap();
            let ffiles = r.read_u64().unwrap();
            let afiles = r.read_u64().unwrap();
            (tfiles, ffiles, afiles)
        };

        let (t0, f0, a0) = query_fsstat(&mut stream, 100);
        assert_eq!(f0, t0 - 1);
        assert_eq!(a0, f0);

        let root = dm.superblock().root_inode;
        dm.create_file(root, "alpha.txt").unwrap();
        dm.create_file(root, "beta.txt").unwrap();
        let (t1, f1, a1) = query_fsstat(&mut stream, 101);
        assert_eq!(t1, t0);
        assert_eq!(f1, f0 - 2);
        assert_eq!(a1, f1);

        dm.delete_file(root, "alpha.txt").unwrap();
        let (_t2, f2, a2) = query_fsstat(&mut stream, 102);
        assert_eq!(f2, f0 - 1);
        assert_eq!(a2, f2);

        drop(stream);
        server.stop();
        drop(server);
        drop(dm);

        // Read-only mount preserves accurate `ffiles` while advertising `afiles == 0`.
        let ro_dm =
            Arc::new(DiskManager::open_read_only_with_storage_mode(&img, None, mode).unwrap());
        let mut ro_srv = OifsNfsServer::bind(ro_dm, NfsMountOptions::default()).unwrap();
        let mut ro_stream = TcpStream::connect(("127.0.0.1", ro_srv.port())).unwrap();
        let ro_fh = mount_root_via_tcp(&mut ro_stream);
        let mut arg = XdrWriter::new();
        arg.write_opaque(&ro_fh);
        let res = rpc_roundtrip(
            &mut ro_stream,
            103,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_FSSTAT,
            &arg.into_bytes(),
        );
        let mut r = XdrReader::new(&res);
        assert_eq!(r.read_u32(), Some(NFS3_OK));
        skip_post_op_attr(&mut r);
        let _ = (r.read_u64(), r.read_u64(), r.read_u64());
        let rt = r.read_u64().unwrap();
        let rf = r.read_u64().unwrap();
        let ra = r.read_u64().unwrap();
        assert_eq!(rt, t0);
        assert_eq!(rf, f0 - 1);
        assert_eq!(ra, 0);

        drop(ro_stream);
        ro_srv.stop();
    }
}

#[test]
fn repro_h10_mnt_enforces_require_auth_sys_and_encrypted_logical_size() {
    let dir = tempdir().unwrap();

    // 1. `MNTPROC3_MNT` MUST reject `AUTH_NONE` when `require_auth_sys = true, allow_other = false`.
    let auth_img = dir.path().join("nfs_mnt_auth.img");
    let auth_dm = Arc::new(DiskManager::open_journaled(&auth_img, 4 * 1024 * 1024).unwrap());
    let auth_opts = NfsMountOptions {
        require_auth_sys: true,
        allow_other: false,
        ..Default::default()
    };
    let mut auth_srv = OifsNfsServer::bind(auth_dm, auth_opts).unwrap();
    let mut auth_stream = TcpStream::connect(("127.0.0.1", auth_srv.port())).unwrap();

    let mut mnt_args = XdrWriter::new();
    mnt_args.write_string("/");
    let req_rec = build_rpc_call_auth_none(
        77,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        &mnt_args.into_bytes(),
    );
    let len = req_rec.len() as u32;
    let hdr = (0x8000_0000u32 | len).to_be_bytes();
    use std::io::{Read, Write};
    auth_stream.write_all(&hdr).unwrap();
    auth_stream.write_all(&req_rec).unwrap();
    auth_stream.flush().unwrap();

    let mut r_hdr = [0u8; 4];
    auth_stream.read_exact(&mut r_hdr).unwrap();
    let r_len = (u32::from_be_bytes(r_hdr) & 0x7FFF_FFFF) as usize;
    let mut r_buf = vec![0u8; r_len];
    auth_stream.read_exact(&mut r_buf).unwrap();
    let mut rr = XdrReader::new(&r_buf);
    assert_eq!(rr.read_u32(), Some(77));
    assert_eq!(rr.read_u32(), Some(RPC_MSG_REPLY));
    assert_eq!(
        rr.read_u32(),
        Some(1),
        "MNTPROC3_MNT with AUTH_NONE must be denied (RPC_REPLY_MSG_DENIED) when require_auth_sys=true"
    );
    drop(auth_stream);
    auth_srv.stop();

    // 2. Uncompressed encrypted file on-disk `inode.size == plaintext.len() + 16`,
    //    yet NFS `GETATTR` and `READ` must expose exact plaintext length without 16B AEAD tail.
    let enc_img = dir.path().join("nfs_enc_raw_size.img");
    let enc_dm = Arc::new(
        DiskManager::open_with_options(
            &enc_img,
            4 * 1024 * 1024,
            Some("nfs_enc_pw"),
            true,
            StorageMode::Mmap,
        )
        .unwrap(),
    );
    let plaintext = b"exact 37-byte plaintext payload!!1234";
    assert_eq!(plaintext.len(), 37);
    let root = enc_dm.superblock().root_inode;
    let ino = enc_dm
        .create_file_with_data(root, "enc_raw.txt", plaintext, CompressionMode::Never)
        .unwrap();
    let raw_inode = enc_dm.read_inode(ino).unwrap();
    assert_eq!(raw_inode.size, 37 + 16, "precondition: raw encrypted stores tag");

    let mut enc_srv = OifsNfsServer::bind(enc_dm, NfsMountOptions::default()).unwrap();
    let mut enc_stream = TcpStream::connect(("127.0.0.1", enc_srv.port())).unwrap();
    let root_fh = mount_root_via_tcp(&mut enc_stream);

    // LOOKUP "enc_raw.txt"
    let mut lk_arg = XdrWriter::new();
    lk_arg.write_opaque(&root_fh);
    lk_arg.write_string("enc_raw.txt");
    let lk_body = rpc_roundtrip(
        &mut enc_stream,
        88,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_LOOKUP,
        &lk_arg.into_bytes(),
    );
    let mut lkr = XdrReader::new(&lk_body);
    assert_eq!(lkr.read_u32(), Some(NFS3_OK));
    let file_fh = lkr.read_opaque(64).unwrap().to_vec();

    // GETATTR -> size must be 37, not 53
    let mut ga_arg = XdrWriter::new();
    ga_arg.write_opaque(&file_fh);
    let ga_body = rpc_roundtrip(
        &mut enc_stream,
        89,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_GETATTR,
        &ga_arg.into_bytes(),
    );
    let mut gar = XdrReader::new(&ga_body);
    assert_eq!(gar.read_u32(), Some(NFS3_OK));
    let _ftype = gar.read_u32().unwrap();
    let _mode = gar.read_u32().unwrap();
    let _nlink = gar.read_u32().unwrap();
    let _uid = gar.read_u32().unwrap();
    let _gid = gar.read_u32().unwrap();
    let getattr_size = gar.read_u64().unwrap();
    assert_eq!(getattr_size, plaintext.len() as u64);

    // READ 128 bytes -> count == 37, eof == true, data == plaintext
    let mut rd_arg = XdrWriter::new();
    rd_arg.write_opaque(&file_fh);
    rd_arg.write_u64(0);
    rd_arg.write_u32(128);
    let rd_body = rpc_roundtrip(
        &mut enc_stream,
        90,
        NFS_PROGRAM,
        NFS_VERSION_3,
        NFSPROC3_READ,
        &rd_arg.into_bytes(),
    );
    let mut rdr = XdrReader::new(&rd_body);
    assert_eq!(rdr.read_u32(), Some(NFS3_OK));
    assert!(skip_post_op_attr(&mut rdr));
    let read_cnt = rdr.read_u32().unwrap();
    let eof = rdr.read_bool().unwrap();
    let read_data = rdr.read_opaque(256).unwrap();
    assert_eq!(read_cnt, plaintext.len() as u32);
    assert!(eof);
    assert_eq!(read_data, plaintext);

    drop(enc_stream);
    enc_srv.stop();
}

#[test]
fn repro_m11_nfs_slowloris_partial_record_aborts_on_stop() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("nfs_slowloris.img");
    let dm = DiskManager::open(&img_path, 4 * 1024 * 1024).unwrap();
    let mut srv = OifsNfsServer::bind(std::sync::Arc::new(dm), NfsMountOptions::default()).unwrap();

    // Open a slowloris connection that sends only 2 of the 4 ONC RPC record-marking header bytes
    // and then stalls indefinitely.
    let mut slow = TcpStream::connect(("127.0.0.1", srv.port())).unwrap();
    slow.write_all(&[0x80, 0x00]).unwrap();
    slow.flush().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));

    let started = std::time::Instant::now();
    srv.stop();
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "OifsNfsServer::stop stalled for {elapsed:?} on a slowloris client"
    );
    drop(slow);
}

#[test]
fn test_w2_nfs_default_requires_auth_sys_single_mount_seal_and_idle_timeout() {
    use std::io::Read;

    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_w2_hardening.img");
    let dm = Arc::new(DiskManager::open(&img, 4 * 1024 * 1024).unwrap());

    // 1. NfsMountOptions::default() enforces AUTH_SYS by default.
    assert!(NfsMountOptions::default().require_auth_sys);
    let opts = NfsMountOptions {
        seal_on_first_mount: true,
        idle_timeout: std::time::Duration::from_millis(200),
        ..NfsMountOptions::default()
    };
    let mut server = OifsNfsServer::bind(Arc::clone(&dm), opts).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();

    // AUTH_NONE EXPORT and MNT are both denied by default.
    for (xid, proc_num, args) in [
        (1u32, MNTPROC3_EXPORT, Vec::new()),
        (2u32, MNTPROC3_MNT, {
            let mut w = XdrWriter::new();
            w.write_string("/");
            w.into_bytes()
        }),
    ] {
        let req = build_rpc_call_auth_none(xid, MOUNT_PROGRAM, MOUNT_VERSION_3, proc_num, &args);
        write_rpc_record(&mut stream, &req).unwrap();
        let reply = read_rpc_record(&mut stream).unwrap().unwrap();
        let mut r = XdrReader::new(&reply);
        assert_eq!(r.read_u32(), Some(xid));
        assert_eq!(r.read_u32(), Some(RPC_MSG_REPLY));
        assert_eq!(r.read_u32(), Some(1)); // RPC_REPLY_MSG_DENIED
    }

    // 2. First authorized MNT succeeds and atomically seals subsequent MNT calls.
    let _root_fh = mount_root_via_tcp(&mut stream);
    let mut mnt_args = XdrWriter::new();
    mnt_args.write_string("/");
    let second_mnt = rpc_roundtrip(
        &mut stream,
        3,
        MOUNT_PROGRAM,
        MOUNT_VERSION_3,
        MNTPROC3_MNT,
        &mnt_args.into_bytes(),
    );
    let mut sr = XdrReader::new(&second_mnt);
    assert_eq!(sr.read_u32(), Some(oifs::nfs::MNT3ERR_ACCES));

    // 3. Idle connection without traffic closes automatically after idle_timeout (200ms).
    std::thread::sleep(std::time::Duration::from_millis(450));
    let mut probe = [0u8; 1];
    let eof_or_reset = match stream.read(&mut probe) {
        Ok(0) => true,
        Err(_) => true,
        Ok(_) => false,
    };
    assert!(eof_or_reset, "idle NFS TCP connection must close after idle_timeout");

    server.stop();
}

#[test]
fn test_f01_nfs_offset_zero_partial_write_preserves_tail_encrypted_and_compressed() {
    for (label, encrypted, comp_mode) in [
        ("encrypted", true, CompressionMode::Never),
        ("compressed", false, CompressionMode::Always),
    ] {
        let dir = tempdir().unwrap();
        let img = dir.path().join(format!("nfs_partial0_{label}.img"));
        let dm = if encrypted {
            Arc::new(DiskManager::create_encrypted(&img, 8 * 1024 * 1024, "nfs-pw-123").unwrap())
        } else {
            Arc::new(DiskManager::open(&img, 8 * 1024 * 1024).unwrap())
        };
        let opts = NfsMountOptions {
            compression_mode: comp_mode,
            ..NfsMountOptions::default()
        };
        let mut server = OifsNfsServer::bind(Arc::clone(&dm), opts).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        let root_fh = mount_root_via_tcp(&mut stream);

        // CREATE file
        let mut create_args = XdrWriter::new();
        create_args.write_opaque(&root_fh);
        create_args.write_string("target.bin");
        create_args.write_u32(oifs::nfs::CREATE_GUARDED);
        write_empty_sattr3(&mut create_args, None);
        let create_reply = rpc_roundtrip(
            &mut stream,
            200,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_CREATE,
            &create_args.into_bytes(),
        );
        let mut cr = XdrReader::new(&create_reply);
        assert_eq!(cr.read_u32(), Some(NFS3_OK), "{label}: CREATE failed");
        assert_eq!(cr.read_bool(), Some(true));
        let file_fh = cr.read_opaque(64).unwrap().to_vec();

        // WRITE initial payload at offset 0
        let initial = vec![b'K'; 4096];
        let mut w1 = XdrWriter::new();
        w1.write_opaque(&file_fh);
        w1.write_u64(0);
        w1.write_u32(initial.len() as u32);
        w1.write_u32(FILE_SYNC);
        w1.write_opaque(&initial);
        let r1 = rpc_roundtrip(
            &mut stream,
            201,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_WRITE,
            &w1.into_bytes(),
        );
        assert_eq!(XdrReader::new(&r1).read_u32(), Some(NFS3_OK));

        // Partial WRITE at offset 0 without SETATTR truncate
        let patch = b"NFS_HEAD";
        let mut w2 = XdrWriter::new();
        w2.write_opaque(&file_fh);
        w2.write_u64(0);
        w2.write_u32(patch.len() as u32);
        w2.write_u32(FILE_SYNC);
        w2.write_opaque(patch);
        let r2 = rpc_roundtrip(
            &mut stream,
            202,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_WRITE,
            &w2.into_bytes(),
        );
        assert_eq!(XdrReader::new(&r2).read_u32(), Some(NFS3_OK));

        // READ back entire file and verify tail was preserved
        let mut rd = XdrWriter::new();
        rd.write_opaque(&file_fh);
        rd.write_u64(0);
        rd.write_u32(8192);
        let rd_reply = rpc_roundtrip(
            &mut stream,
            203,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_READ,
            &rd.into_bytes(),
        );
        let mut rr = XdrReader::new(&rd_reply);
        assert_eq!(rr.read_u32(), Some(NFS3_OK));
        let _ = skip_post_op_attr(&mut rr);
        let count = rr.read_u32().unwrap();
        let eof = rr.read_bool().unwrap();
        let data = rr.read_opaque(8192).unwrap();
        assert_eq!(count as usize, initial.len(), "{label}: count");
        assert!(eof);
        let mut expected = initial;
        expected[..patch.len()].copy_from_slice(patch);
        assert_eq!(data, expected.as_slice(), "{label}: tail corrupted");

        server.stop();
    }
}

#[test]
fn test_p02_write_rpc_record_coalesces_header_and_handles_partial_vectored() {
    use std::io::{IoSlice, Write};

    struct MockVectoredWriter {
        buf: Vec<u8>,
        max_step: usize,
        inject_eintr: bool,
        step_idx: usize,
        vectored_calls: usize,
        scalar_calls: usize,
        flushes: usize,
    }

    impl MockVectoredWriter {
        fn new(max_step: usize, inject_eintr: bool) -> Self {
            Self {
                buf: Vec::new(),
                max_step,
                inject_eintr,
                step_idx: 0,
                vectored_calls: 0,
                scalar_calls: 0,
                flushes: 0,
            }
        }
    }

    impl Write for MockVectoredWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.scalar_calls += 1;
            self.step_idx += 1;
            if self.inject_eintr && self.step_idx.is_multiple_of(3) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "mock eintr",
                ));
            }
            let take = buf.len().min(self.max_step);
            self.buf.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
            self.vectored_calls += 1;
            self.step_idx += 1;
            if self.inject_eintr && self.step_idx % 2 == 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "mock eintr",
                ));
            }
            let mut remaining = self.max_step;
            let mut total = 0usize;
            for slice in bufs {
                if remaining == 0 {
                    break;
                }
                let take = slice.len().min(remaining);
                self.buf.extend_from_slice(&slice[..take]);
                total += take;
                remaining -= take;
            }
            Ok(total)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    let payload: Vec<u8> = (0..1300).map(|i| ((i * 37) % 251) as u8).collect();
    let mut expected = Vec::with_capacity(4 + payload.len());
    expected.extend_from_slice(&(0x8000_0000u32 | (payload.len() as u32)).to_be_bytes());
    expected.extend_from_slice(&payload);

    // 1. Fast path: entire record coalesced into a single `write_vectored` call + flush.
    let mut single = MockVectoredWriter::new(usize::MAX, false);
    write_rpc_record(&mut single, &payload).expect("single vectored write");
    assert_eq!(single.vectored_calls, 1);
    assert_eq!(single.scalar_calls, 0);
    assert_eq!(single.flushes, 1);
    assert_eq!(single.buf, expected);

    // 2. Partial vectored stepping (1, 2, 4, 5 bytes) with EINTR retries.
    for step in [1usize, 2, 4, 5] {
        let mut partial = MockVectoredWriter::new(step, true);
        write_rpc_record(&mut partial, &payload).expect("partial vectored write");
        assert_eq!(partial.flushes, 1);
        assert_eq!(partial.buf, expected, "mismatch for max_step={step}");
    }

    // 3. Empty payload edge case (header-only 4-byte record).
    let mut empty_w = MockVectoredWriter::new(usize::MAX, false);
    write_rpc_record(&mut empty_w, &[]).expect("empty payload record");
    assert_eq!(empty_w.vectored_calls, 1);
    assert_eq!(empty_w.scalar_calls, 0);
    assert_eq!(empty_w.buf, (0x8000_0000u32).to_be_bytes());
}

#[test]
fn test_p01_nfs_read_raw_sparse_compressed_encrypted_seekable_and_errors() {
    fn parse_rpc_body(reply: &[u8], expected_xid: u32) -> &[u8] {
        let mut r = XdrReader::new(reply);
        assert_eq!(r.read_u32(), Some(expected_xid));
        assert_eq!(r.read_u32(), Some(RPC_MSG_REPLY));
        assert_eq!(r.read_u32(), Some(RPC_REPLY_MSG_ACCEPTED));
        let _verf_flavor = r.read_u32().unwrap();
        let _verf_body = r.read_opaque(400).unwrap();
        assert_eq!(r.read_u32(), Some(RPC_ACCEPT_SUCCESS));
        &reply[r.position()..]
    }

    fn dispatch_nfs_read(fs: &OifsNfsFs, xid: u32, fh: &[u8], offset: u64, count: u32) -> Vec<u8> {
        let mut args = XdrWriter::new();
        args.write_opaque(fh);
        args.write_u64(offset);
        args.write_u32(count);
        let call = build_rpc_call(xid, NFS_PROGRAM, NFS_VERSION_3, NFSPROC3_READ, &args.into_bytes());
        let reply = fs.dispatch_rpc(&call);
        parse_rpc_body(&reply, xid).to_vec()
    }

    let dir = tempdir().unwrap();

    // Plain image: raw, sparse hole, compressed, directory, unlinked stale handle.
    {
        let dm = Arc::new(
            DiskManager::open(dir.path().join("p01_plain.img"), 16 * 1024 * 1024).unwrap(),
        );
        let root = dm.superblock().root_inode;

        let raw_ino = dm.create_file(root, "raw.bin").unwrap();
        let raw_data: Vec<u8> = (0..7000).map(|i| (i % 241) as u8).collect();
        dm.write_data(raw_ino, 0, &raw_data, CompressionMode::Never)
            .unwrap();

        let sparse_ino = dm.create_file(root, "sparse.bin").unwrap();
        dm.write_data(sparse_ino, 16384, b"SPARSE_TAIL", CompressionMode::Never)
            .unwrap();

        let comp_ino = dm.create_file(root, "comp.bin").unwrap();
        let comp_data: Vec<u8> = b"OIFS-NFS-COMP-".iter().copied().cycle().take(9000).collect();
        dm.write_data(comp_ino, 0, &comp_data, CompressionMode::Always)
            .unwrap();

        let subdir_ino = dm.create_directory(root, "sub").unwrap();
        let doomed_ino = dm.create_file(root, "doomed.bin").unwrap();
        dm.write_data(doomed_ino, 0, b"bye", CompressionMode::Never)
            .unwrap();

        let fs = OifsNfsFs::from_arc(dm.clone(), NfsMountOptions::default());
        let fh_for = |ino| NfsFileHandle::new(fs.fs_generation(), ino).to_bytes();

        // Raw mid-slice + short tail (eof=true) + non-aligned count (padding check)
        let body = dispatch_nfs_read(&fs, 1, &fh_for(raw_ino), 123, 2501);
        let mut r = XdrReader::new(&body);
        assert_eq!(r.read_u32(), Some(NFS3_OK));
        assert!(skip_post_op_attr(&mut r));
        assert_eq!(r.read_u32(), Some(2501));
        assert_eq!(r.read_bool(), Some(false));
        assert_eq!(r.read_opaque(4096).unwrap(), &raw_data[123..123 + 2501]);

        let tail_body = dispatch_nfs_read(&fs, 2, &fh_for(raw_ino), 6900, 4096);
        let mut tr = XdrReader::new(&tail_body);
        assert_eq!(tr.read_u32(), Some(NFS3_OK));
        assert!(skip_post_op_attr(&mut tr));
        assert_eq!(tr.read_u32(), Some(100));
        assert_eq!(tr.read_bool(), Some(true));
        assert_eq!(tr.read_opaque(4096).unwrap(), &raw_data[6900..]);

        // Sparse hole + tail
        let sp_body = dispatch_nfs_read(&fs, 3, &fh_for(sparse_ino), 12288, 8192);
        let mut sr = XdrReader::new(&sp_body);
        assert_eq!(sr.read_u32(), Some(NFS3_OK));
        assert!(skip_post_op_attr(&mut sr));
        let sp_cnt = sr.read_u32().unwrap();
        assert_eq!(sp_cnt as usize, 4096 + b"SPARSE_TAIL".len());
        assert_eq!(sr.read_bool(), Some(true));
        let sp_got = sr.read_opaque(8192).unwrap();
        assert!(sp_got[..4096].iter().all(|&b| b == 0));
        assert_eq!(&sp_got[4096..], b"SPARSE_TAIL");

        // Compressed
        let cmp_body = dispatch_nfs_read(&fs, 4, &fh_for(comp_ino), 500, 3333);
        let mut cr = XdrReader::new(&cmp_body);
        assert_eq!(cr.read_u32(), Some(NFS3_OK));
        assert!(skip_post_op_attr(&mut cr));
        assert_eq!(cr.read_u32(), Some(3333));
        assert_eq!(cr.read_bool(), Some(false));
        assert_eq!(cr.read_opaque(4096).unwrap(), &comp_data[500..500 + 3333]);

        // Directory -> NFS3ERR_ISDIR with post_op_attr
        let dir_body = dispatch_nfs_read(&fs, 5, &fh_for(subdir_ino), 0, 64);
        let mut dr = XdrReader::new(&dir_body);
        assert_eq!(dr.read_u32(), Some(NFS3ERR_ISDIR));
        assert!(skip_post_op_attr(&mut dr));

        // Unlinked file -> NFS3ERR_STALE
        let doomed_fh = fh_for(doomed_ino);
        dm.delete_file(root, "doomed.bin").unwrap();
        let stale_body = dispatch_nfs_read(&fs, 6, &doomed_fh, 0, 64);
        let mut str_r = XdrReader::new(&stale_body);
        assert_eq!(str_r.read_u32(), Some(NFS3ERR_STALE));
        assert!(!skip_post_op_attr(&mut str_r));
    }

    // Encrypted image: non-seekable (no +16 AEAD tag leak) and seekable 64K
    {
        let dm = Arc::new(
            DiskManager::open_with_options(
                dir.path().join("p01_enc.img"),
                16 * 1024 * 1024,
                Some("p01-nfs-pw"),
                false,
                StorageMode::Mmap,
            )
            .unwrap(),
        );
        let root = dm.superblock().root_inode;
        let enc_ino = dm.create_file(root, "enc.bin").unwrap();
        let enc_plain = b"secret-nfs-p01-payload-123";
        dm.write_data(enc_ino, 0, enc_plain, CompressionMode::Never)
            .unwrap();

        let seek_ino = dm.create_file(root, "seek_enc.bin").unwrap();
        let seek_plain: Vec<u8> = (0..(70 * 1024)).map(|i| ((i * 17) % 251) as u8).collect();
        dm.write_data(
            seek_ino,
            0,
            &seek_plain,
            CompressionMode::Seekable {
                chunk_size: 65536,
                level: 1,
            },
        )
        .unwrap();

        let fs = OifsNfsFs::from_arc(dm, NfsMountOptions::default());
        let fh_for = |ino| NfsFileHandle::new(fs.fs_generation(), ino).to_bytes();

        let enc_body = dispatch_nfs_read(&fs, 7, &fh_for(enc_ino), 0, 4096);
        let mut er = XdrReader::new(&enc_body);
        assert_eq!(er.read_u32(), Some(NFS3_OK));
        assert!(skip_post_op_attr(&mut er));
        assert_eq!(er.read_u32(), Some(enc_plain.len() as u32));
        assert_eq!(er.read_bool(), Some(true));
        assert_eq!(er.read_opaque(4096).unwrap(), enc_plain);

        let seek_body = dispatch_nfs_read(&fs, 8, &fh_for(seek_ino), 65000, 4096);
        let mut skr = XdrReader::new(&seek_body);
        assert_eq!(skr.read_u32(), Some(NFS3_OK));
        assert!(skip_post_op_attr(&mut skr));
        assert_eq!(skr.read_u32(), Some(4096));
        assert_eq!(skr.read_bool(), Some(false));
        assert_eq!(skr.read_opaque(4096).unwrap(), &seek_plain[65000..65000 + 4096]);
    }
}

#[test]
fn test_nfs_setattr_sattrguard3_enforces_not_sync() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("nfs_guard.img");
    let dm = Arc::new(DiskManager::open(&img, 4 * 1024 * 1024).unwrap());
    let root = dm.superblock().root_inode;
    let ino_id = dm.create_file(root, "guarded.txt").unwrap();
    dm.write_data(ino_id, 0, b"0123456789abcdef", CompressionMode::Never)
        .unwrap();
    let ino = dm.read_inode(ino_id).unwrap();
    let cur_ctime_sec = u32::try_from(ino.created_at.max(ino.modified_at)).unwrap_or(u32::MAX);

    let fs = OifsNfsFs::from_arc(Arc::clone(&dm), NfsMountOptions::default());
    let fh = NfsFileHandle::new(fs.fs_generation(), ino_id).to_bytes();

    let send_setattr = |xid: u32, new_size: u64, g_sec: u32, g_nsec: u32| -> u32 {
        let mut args = XdrWriter::new();
        args.write_opaque(&fh);
        write_empty_sattr3(&mut args, Some(new_size));
        args.write_bool(true); // sattrguard3 check = true
        args.write_u32(g_sec);
        args.write_u32(g_nsec);
        let reply = fs.dispatch_rpc(&build_rpc_call(
            xid,
            NFS_PROGRAM,
            NFS_VERSION_3,
            NFSPROC3_SETATTR,
            &args.into_bytes(),
        ));
        let mut r = XdrReader::new(&reply);
        // Skip RPC reply header (xid, msg_type, reply_stat, verf_flavor, verf_len, accept_stat)
        let _ = r.read_u32();
        let _ = r.read_u32();
        let _ = r.read_u32();
        let _ = r.read_u32();
        let _ = r.read_u32();
        let _ = r.read_u32();
        r.read_u32().expect("nfsstat3")
    };

    // 1. Mismatched ctime seconds -> NFS3ERR_NOT_SYNC, size stays 16
    assert_eq!(send_setattr(1, 0, cur_ctime_sec ^ 1, 0), NFS3ERR_NOT_SYNC);
    assert_eq!(dm.read_inode(ino_id).unwrap().size, 16);

    // 2. Mismatched ctime nanoseconds -> NFS3ERR_NOT_SYNC, size stays 16
    assert_eq!(send_setattr(2, 4, cur_ctime_sec, 1), NFS3ERR_NOT_SYNC);
    assert_eq!(dm.read_inode(ino_id).unwrap().size, 16);

    // 3. Exact matching ctime -> NFS3_OK, size truncated to 4
    assert_eq!(send_setattr(3, 4, cur_ctime_sec, 0), NFS3_OK);
    assert_eq!(dm.read_inode(ino_id).unwrap().size, 4);
}
