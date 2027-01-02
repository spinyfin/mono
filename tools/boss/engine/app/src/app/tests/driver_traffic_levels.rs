use super::*;
use boss_protocol::{
    DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DriverTrafficLevel, DriverTrafficLevels, DriverTrafficSplit, FrontendEvent,
};

fn dispatch(state: &Arc<ServerState>, sink: Arc<SessionSink>, request_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink)
        .session_id("caller")
        .request_id(request_id)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn next_event(sink: &SessionSink, request_id: Option<&str>) -> FrontendEvent {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(envelope.request_id.as_deref(), request_id);
    envelope.payload
}

fn todays_custom_split() -> DriverTrafficSplit {
    DriverTrafficSplit {
        grok: 65,
        agy: 15,
        agy_3p: 15,
        codex: 5,
        claude: 0,
        kiro: 0,
        bedrock: 0,
        openrouter: 0,
    }
}

fn example_split() -> DriverTrafficSplit {
    DriverTrafficSplit {
        grok: 60,
        agy: 15,
        agy_3p: 15,
        codex: 5,
        bedrock: 5,
        claude: 0,
        kiro: 0,
        openrouter: 0,
    }
}

#[tokio::test]
async fn get_includes_custom_levels_status_without_rewriting_the_split() {
    let (state, _dir) = test_server_state();
    let custom = todays_custom_split();
    state.work_db.set_driver_traffic_split(custom).unwrap();
    let caller = make_session_sink();
    crate::app::engine_meta::handle_get_driver_traffic_split(
        dispatch(&state, caller.clone(), "get-levels"),
        boss_protocol::rpc::GetDriverTrafficSplit,
    )
    .await;
    match next_event(&caller, Some("get-levels")).await {
        FrontendEvent::DriverTrafficSplitResult { split, levels, .. } => {
            assert_eq!(split, custom);
            assert!(levels.custom);
            assert_eq!(levels.levels, Some(DriverTrafficLevels::closest(custom)));
            assert!(!levels.preview);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), custom);
}

#[tokio::test]
async fn set_level_replies_and_publishes_the_converted_split() {
    let (state, _dir) = test_server_state();
    state.work_db.set_driver_traffic_split(todays_custom_split()).unwrap();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    state.topic_broker.register_session("caller", caller.clone()).await;
    state
        .topic_broker
        .register_session("subscriber", subscriber.clone())
        .await;
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;

    crate::app::engine_meta::handle_set_driver_traffic_level(
        dispatch(&state, caller.clone(), "set-level"),
        boss_protocol::rpc::SetDriverTrafficLevel {
            driver: DRIVER_SLUG_BEDROCK.to_owned(),
            level: DriverTrafficLevel::ALittle,
        },
    )
    .await;
    match next_event(&caller, Some("set-level")).await {
        FrontendEvent::DriverTrafficSplitResult { split, levels, .. } => {
            assert_eq!(split, example_split());
            assert!(!levels.custom);
            assert!(!levels.preview);
            assert_eq!(levels.levels.unwrap().bedrock, DriverTrafficLevel::ALittle);
        }
        other => panic!("{other:?}"),
    }
    match next_event(&subscriber, None).await {
        FrontendEvent::DriverTrafficSplitResult { split, levels, .. } => {
            assert_eq!(split, example_split());
            assert!(!levels.preview);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), example_split());
}

#[tokio::test]
async fn preview_replies_without_persisting_or_publishing() {
    let (state, _dir) = test_server_state();
    let custom = todays_custom_split();
    state.work_db.set_driver_traffic_split(custom).unwrap();
    let caller = make_session_sink();
    let subscriber = make_session_sink();
    state.topic_broker.register_session("caller", caller.clone()).await;
    state
        .topic_broker
        .register_session("subscriber", subscriber.clone())
        .await;
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;

    crate::app::engine_meta::handle_preview_driver_traffic_level(
        dispatch(&state, caller.clone(), "preview-level"),
        boss_protocol::rpc::PreviewDriverTrafficLevel {
            driver: DRIVER_SLUG_BEDROCK.to_owned(),
            level: DriverTrafficLevel::ALittle,
        },
    )
    .await;
    match next_event(&caller, Some("preview-level")).await {
        FrontendEvent::DriverTrafficSplitResult { split, levels, .. } => {
            assert_eq!(split, example_split());
            assert!(levels.preview);
            assert!(!levels.custom);
        }
        other => panic!("{other:?}"),
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), subscriber.next())
            .await
            .is_err()
    );
    assert_eq!(state.work_db.get_driver_traffic_split().unwrap(), custom);
}

#[tokio::test]
async fn last_on_off_is_a_work_error() {
    let (state, _dir) = test_server_state();
    state
        .work_db
        .set_driver_traffic_level(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::ALot)
        .unwrap();
    let caller = make_session_sink();
    crate::app::engine_meta::handle_set_driver_traffic_level(
        dispatch(&state, caller.clone(), "last-on"),
        boss_protocol::rpc::SetDriverTrafficLevel {
            driver: DRIVER_SLUG_CLAUDE.to_owned(),
            level: DriverTrafficLevel::Off,
        },
    )
    .await;
    match next_event(&caller, Some("last-on")).await {
        FrontendEvent::WorkError { message } => {
            assert!(message.contains("last driver that is on"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn availability_push_carries_levels() {
    let (state, _dir) = test_server_state();
    let custom = todays_custom_split();
    state.work_db.set_driver_traffic_split(custom).unwrap();
    let subscriber = make_session_sink();
    state
        .topic_broker
        .register_session("subscriber", subscriber.clone())
        .await;
    state
        .topic_broker
        .subscribe("subscriber", &[boss_protocol::TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()])
        .await;
    state.publish_driver_availability_if_changed().await;
    let levels = match next_event(&subscriber, None).await {
        FrontendEvent::DriverTrafficSplitResult { levels, .. } => levels,
        other => panic!("{other:?}"),
    };
    assert!(levels.custom);
    assert_eq!(levels.levels, Some(DriverTrafficLevels::closest(custom)));
}
