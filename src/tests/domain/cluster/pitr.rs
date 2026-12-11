mod unit {
    use crate::domain::postgres::cluster::pitr::position::{
        format_lsn, lineage, parse_lsn, parse_segment_file_name, segment_file_name, segment_start,
    };
    use crate::domain::postgres::cluster::pitr::reconcile::decide;
    use crate::domain::postgres::cluster::pitr::{
        durable_slot, work_slot, CursorFacts, Reconciliation, SlotState,
    };

    const SEGMENT_SIZE: u64 = 16 * 1024 * 1024;

    fn slot(restart_lsn: Option<u64>, wal_status: Option<&str>) -> SlotState {
        SlotState {
            restart_lsn,
            wal_status: wal_status.map(str::to_string),
            active: false,
        }
    }

    fn cursor(position: u64, lineage: &str) -> CursorFacts {
        CursorFacts {
            position,
            lineage: lineage.to_string(),
        }
    }

    #[test]
    fn lsn_round_trips() {
        assert_eq!(parse_lsn("0/3000028").unwrap(), 0x3000028);
        assert_eq!(parse_lsn("16/B374D848").unwrap(), 0x16_B374D848);
        assert_eq!(format_lsn(0x16_B374D848), "16/B374D848");
        assert!(parse_lsn("zz").is_err());
    }

    #[test]
    fn segment_names_follow_postgres() {
        assert_eq!(segment_start(0x3000028, SEGMENT_SIZE), 0x3000000);
        assert_eq!(
            segment_file_name(1, 0x3000028, SEGMENT_SIZE),
            "000000010000000000000003"
        );
        assert_eq!(
            segment_file_name(2, 0x16_B374D848, SEGMENT_SIZE),
            "0000000200000016000000B3"
        );
        assert_eq!(
            parse_segment_file_name("000000010000000000000003", SEGMENT_SIZE),
            Some((1, 0x3000000))
        );
        assert_eq!(
            parse_segment_file_name("000000010000000000000003.partial", SEGMENT_SIZE),
            None
        );
        assert_eq!(parse_segment_file_name("00000002.history", SEGMENT_SIZE), None);
    }

    #[test]
    fn slot_names() {
        let generated_id = "40875631-E3D2-4dfe-a26b-2a347ecc64fd";
        assert_eq!(
            durable_slot(generated_id),
            "portabase_40875631e3d24dfea26b2a347ecc64fd"
        );
        assert!(work_slot(generated_id).ends_with("_work"));
        assert!(durable_slot(generated_id).len() <= 63);
        assert!(work_slot(generated_id).len() <= 63);
    }

    #[test]
    fn lineage_text() {
        assert_eq!(lineage(7312345678901234567, 3), "7312345678901234567:3");
    }

    #[test]
    fn reconcile_cases() {
        assert_eq!(decide(None, None, "1:1"), Reconciliation::CreateFresh);
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), Some("reserved"))), "1:1"),
            Reconciliation::Resume
        );
        assert_eq!(
            decide(Some(&cursor(200, "1:1")), Some(&slot(Some(100), None)), "1:1"),
            Reconciliation::AdvanceDurable(200)
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(300), None)), "1:1"),
            Reconciliation::Gap { from: 100, recreate: false }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), None, "1:1"),
            Reconciliation::Gap { from: 100, recreate: true }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(None, None)), "1:1"),
            Reconciliation::Gap { from: 100, recreate: true }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), Some("lost"))), "1:1"),
            Reconciliation::Gap { from: 100, recreate: true }
        );
        assert_eq!(
            decide(Some(&cursor(100, "1:1")), Some(&slot(Some(100), None)), "1:2"),
            Reconciliation::NewLineage
        );
        assert_eq!(
            decide(None, Some(&slot(Some(100), None)), "1:1"),
            Reconciliation::Resume
        );
    }
}
