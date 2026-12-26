//! Golden JSON for `open_items` Environment index records.

use std::collections::BTreeMap;

use serde_json::json;
use stead_protocol::layout::{LayoutOp, TabId, TabPosition, ThreadLayout};
use stead_protocol::open_items::{MAX_LAYOUT_REVISION, OPEN_ITEMS_RECORD_KIND, OpenItemsRecord};
use stead_protocol::project::ProjectId;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

#[test]
fn open_items_record_kind_and_revision_bound_match_wire_contract() {
    assert_eq!(OPEN_ITEMS_RECORD_KIND, "open_items");
    assert_eq!(MAX_LAYOUT_REVISION, (1u64 << 53) - 1);
}

#[test]
fn open_items_record_round_trips_empty_and_populated_shapes() {
    let project_id = ProjectId::new("prj_01");
    let empty = OpenItemsRecord::empty(project_id.clone());
    let golden_empty = json!({
        "project_id": "prj_01",
        "threads": [],
        "terminals": [],
        "layouts": {},
    });
    assert_eq!(serde_json::to_value(&empty).unwrap(), golden_empty);
    assert_eq!(
        serde_json::from_value::<OpenItemsRecord>(golden_empty).unwrap(),
        empty
    );

    let thread_id = ThreadId::new("thr_01");
    let trm_conv = TerminalId::new("trm_01");
    let trm_tab = TerminalId::new("trm_02");
    let trm_project = TerminalId::new("trm_03");
    let mut layout = LayoutOp::SetConversationPane {
        terminal: trm_conv.clone(),
    }
    .apply(&ThreadLayout::new())
    .unwrap();
    layout = LayoutOp::OpenTab {
        tab: TabId::new("tab_01"),
        terminal: trm_tab.clone(),
        position: TabPosition::End,
    }
    .apply(&layout)
    .unwrap();
    layout.revision = 2;

    let populated = OpenItemsRecord {
        project_id,
        threads: vec![thread_id.clone()],
        terminals: vec![trm_conv, trm_tab, trm_project],
        layouts: BTreeMap::from([(thread_id, layout)]),
    };
    let golden_populated = json!({
        "project_id": "prj_01",
        "threads": ["thr_01"],
        "terminals": ["trm_01", "trm_02", "trm_03"],
        "layouts": {
            "thr_01": {
                "version": 1,
                "revision": 2,
                "conversation_pane": { "terminal": "trm_01", "visible": true },
                "tabs": [
                    {
                        "id": "tab_01",
                        "kind": "terminal",
                        "name": null,
                        "root": { "pane": "trm_02" }
                    }
                ]
            }
        }
    });
    assert_eq!(serde_json::to_value(&populated).unwrap(), golden_populated);
    assert_eq!(
        serde_json::from_value::<OpenItemsRecord>(golden_populated).unwrap(),
        populated
    );
}
