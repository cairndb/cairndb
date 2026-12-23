//! Compression of what is sent (`spec/encryption.md` section 4.6): devices with the option on
//! and off read each other's batches and snapshots, and a content that does not decompress is
//! refused.

use super::*;

use cairndb::SnapshotLoad;
use cairndb_sync::snapshot::{ContentReader, ContentWriter};

/// About 250 KB of text in lines that differ a little.
fn text(seed: usize) -> String {
    (0..7_000).fold(String::new(), |text, line| {
        text + &format!("line {line} of the text that {seed} wrote\n")
    })
}

/// Device `at` writes 250 KB to each of five records.
pub(crate) fn write_much(world: &mut World, at: usize) {
    for (n, key) in KEYS.iter().take(5).enumerate() {
        let db = world.devices[at].db();
        let name = Value::from(text(world.step as usize + n).as_str());
        if db.get("items", key).unwrap().is_some() {
            let change = BTreeMap::from([("name".to_owned(), name)]);
            db.write(|tx| tx.update("items", key, &change)).unwrap();
        } else {
            let id = ("id".to_owned(), Value::from(*key));
            let record = BTreeMap::from([id, ("name".to_owned(), name)]);
            db.write(|tx| tx.insert("items", &record)).unwrap();
        }
    }
    world.step += 5;
    let clock = world.clock(at);
    host!(world, at, |h, db| h.local_writes(db, clock)).unwrap();
}

/// A sends compressed and B not, or the other way round; C joins from the snapshot one of them
/// made. All end with the same records, and compressed bytes are far fewer.
#[test]
fn devices_with_and_without_compression_read_each_other() {
    for compresses in [true, false] {
        let mut opts = options();
        opts.snapshot_transactions = 1;
        opts.compress_before_encryption = compresses;
        let mut world = World::new(opts);
        let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
        world.create(a);
        world.settle();
        world.options.compress_before_encryption = !compresses;
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        for (at, compressed) in [(a, compresses), (b, !compresses)] {
            world.traffic.reset();
            write_much(&mut world, at);
            world.settle();
            assert_same_records(&world, &[a, b]);
            let sent = world.traffic.of(at, Way::Up);
            let sent: u64 = sent
                .filter(|(name, _)| *name == "putBatches")
                .map(|(_, count)| count.bytes)
                .sum();
            // Five records of about 250 KB.
            assert_eq!(sent < 600_000, compressed, "{sent} bytes");
            assert!(compressed || sent > 1_000_000, "{sent} bytes");
        }
        world.report();
        world.report();
        let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
        let header = world.relay.store().inner.snapshot(&sync_id).unwrap();
        let header = SnapshotHeader::decode(&header.expect("a snapshot is current")).unwrap();
        let body = header.body();
        assert!(body.content.size > 1 << 20, "more than one block");
        match body.content.compression {
            Compression::LZ4 => assert!(body.size * 2 < body.content.size),
            _ => assert!(body.size > body.content.size),
        }
        let maker = world.signed.iter().find(|s| s.fingerprint == body.signer);
        let maker = maker.expect("it sent a report").at;
        let maker_compresses = (maker == a) == compresses;
        assert_eq!(
            body.content.compression == Compression::LZ4,
            maker_compresses
        );

        world.pair(a, c, CodeKind::Scanned, false);
        world.settle();
        assert!(flows::started_from_a_snapshot(&mut world, c));
        assert_same_records(&world, &[a, b, c]);
    }
}

/// The core reads a content while it is decompressed. One damaged after its first block leaves
/// nothing behind, and the reader says that the content was at fault, not the storage.
#[test]
fn a_content_that_does_not_decompress_leaves_nothing_behind() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    write_much(&mut world, a);
    let from = world.devices[a].db();
    let mut writer = ContentWriter::new(Vec::new());
    let frontier = from.version_vector().unwrap();
    from.export_snapshot(&frontier, &mut writer).unwrap();
    let (stream, form) = writer.finish().unwrap();
    assert!(form.size > 1 << 20, "more than one block");

    let mut damaged = stream.clone();
    damaged.truncate(stream.len() - 1);
    let to = world.devices[b].db.as_mut().unwrap();
    let mut load = SnapshotLoad::default();
    load.ids = Some(frontier.keys().copied().collect());
    let mut content = ContentReader::new(form, &damaged).unwrap();
    let error = to.load_snapshot(&mut content, &load).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(content.is_damaged());
    assert!(to.version_vector().unwrap().is_empty());

    let mut content = ContentReader::new(form, &stream).unwrap();
    to.load_snapshot(&mut content, &load).unwrap();
    assert!(!content.is_damaged());
    assert_same_records(&world, &[a, b]);
}
