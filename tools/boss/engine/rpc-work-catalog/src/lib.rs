//! Work catalog RPC owner. Mutations commit before the app publishes revisions.

use boss_protocol::rpc::replies;
use boss_rpc_handler_context::RpcResult;
use std::sync::Arc;

#[cfg(test)]
use boss_protocol::FrontendRequest;
use boss_protocol::{FrontendEvent, TOPIC_WORK_PRODUCTS, rpc, work_product_topic};
use boss_rpc_handler_context::{
    RequestContext, ResponseSink, WorkInvalidation, WorkItemResolver, WorkPublisher, send_push, send_response,
    send_response_with_revision, send_work_error, work_item_id,
};
use boss_work_db::WorkItem;

pub type Dispatch = RequestContext<dyn CatalogServices>;
type SessionSink = dyn ResponseSink;

#[async_trait::async_trait]
pub trait CatalogServices: WorkItemResolver + WorkPublisher {
    fn design_doc_review_revision_enabled(&self) -> bool;
    async fn transport_default_created_via(&self, session_id: &str) -> String {
        let _ = session_id;
        boss_protocol::CREATED_VIA_MAC_APP.to_owned()
    }
    fn design_docs(&self) -> &Arc<boss_engine_design_docs::DesignDocsService>;
    fn design_doc_revalidation(&self) -> &Arc<design_docs::RevalidationRegistry>;
    fn release_execution(&self, execution_id: String, active_runs: Vec<String>);
}

async fn publish_work_invalidation(
    services: &Arc<dyn CatalogServices>,
    session_id: &str,
    request_id: &str,
    topics: Vec<String>,
    reason: &str,
    product_id: Option<String>,
    item_ids: Vec<String>,
) -> u64 {
    services
        .publish_work_invalidation(WorkInvalidation {
            session_id: session_id.to_owned(),
            request_id: request_id.to_owned(),
            topics,
            reason: reason.to_owned(),
            product_id,
            item_ids,
        })
        .await
}

pub mod dependencies;
pub mod design_docs;
pub mod ideas;
pub mod products;
pub mod projects;

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Services {
        db: Arc<boss_work_db::WorkDb>,
        revision: AtomicU64,
        publications: Mutex<Vec<WorkInvalidation>>,
    }

    #[async_trait]
    impl WorkItemResolver for Services {
        async fn resolve_work_item_id(&self, id: &str) -> anyhow::Result<String> {
            self.db.resolve_work_item_ref(id)
        }
        async fn resolve_work_item_id_including_deleted(&self, id: &str) -> anyhow::Result<String> {
            self.db.resolve_work_item_ref_including_deleted(id)
        }
    }

    #[async_trait]
    impl WorkPublisher for Services {
        fn current_work_revision(&self) -> u64 {
            self.revision.load(Ordering::SeqCst)
        }
        async fn publish_work_invalidation(&self, invalidation: WorkInvalidation) -> u64 {
            // Reading through a separate connection proves publication follows commit.
            let reader = boss_work_db::WorkDb::open_existing(self.db_path()).unwrap();
            for id in &invalidation.item_ids {
                reader
                    .get_work_item(id)
                    .expect("mutation must be committed before publication");
            }
            self.publications.lock().unwrap().push(invalidation);
            self.revision.fetch_add(1, Ordering::SeqCst) + 1
        }
        fn resolve_status_actor(&self, _: Option<i32>) -> &'static str {
            "human"
        }
        async fn resolve_write_basis(self: Arc<Self>, _: Option<i32>, _: &str, _: &str, source: &str) -> String {
            source.to_owned()
        }
    }

    impl Services {
        fn db_path(&self) -> std::path::PathBuf {
            self.db
                .connect()
                .unwrap()
                .query_row("SELECT file FROM pragma_database_list WHERE name = 'main'", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap()
                .into()
        }
    }

    #[async_trait]
    impl CatalogServices for Services {
        fn design_doc_review_revision_enabled(&self) -> bool {
            true
        }
        async fn transport_default_created_via(&self, _: &str) -> String {
            boss_protocol::CREATED_VIA_MAC_APP.to_owned()
        }
        fn design_docs(&self) -> &Arc<boss_engine_design_docs::DesignDocsService> {
            panic!("not a document request")
        }
        fn design_doc_revalidation(&self) -> &Arc<design_docs::RevalidationRegistry> {
            panic!("not a document request")
        }
        fn release_execution(&self, _: String, _: Vec<String>) {
            panic!("no worker is running")
        }
    }

    fn context(
        services: &Arc<Services>,
        sink: &Arc<boss_rpc_handler_context::test_support::RecordingSink>,
    ) -> Dispatch {
        Dispatch::builder()
            .services(services.clone())
            .work_db(services.db.clone())
            .sink(sink.clone())
            .request_id("request")
            .session_id("session")
            .build()
    }

    #[tokio::test]
    async fn committed_product_is_published_before_its_revisioned_response() {
        let (_dir, db) = boss_work_db_test_support::open_db();
        let services = Arc::new(Services {
            db: Arc::new(db),
            revision: AtomicU64::new(40),
            publications: Mutex::new(Vec::new()),
        });
        let sink = boss_rpc_handler_context::test_support::make_session_sink();
        products::handle_create_product(
            context(&services, &sink),
            (FrontendRequest::CreateProduct {
                input: boss_protocol::CreateProductInput::builder().name("Catalog").build(),
            })
            .try_into()
            .unwrap(),
        )
        .await;
        let response = sink.next().await.unwrap();
        assert_eq!(response.request_id.as_deref(), Some("request"));
        assert_eq!(response.revision, Some(41));
        let FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(product),
        } = response.payload
        else {
            panic!("expected product creation response");
        };
        {
            let publications = services.publications.lock().unwrap();
            let publication = publications.first().expect("creation must publish");
            assert_eq!(publication.item_ids, vec![product.id.clone()]);
            assert_eq!(
                publication.topics,
                vec![TOPIC_WORK_PRODUCTS.to_owned(), work_product_topic(&product.id)]
            );
            assert_eq!(publication.reason, "product_created");
            assert_eq!(publication.session_id, "session");
            assert_eq!(publication.request_id, "request");
        }
        products::handle_list_products(
            context(&services, &sink),
            (FrontendRequest::ListProducts).try_into().unwrap(),
        )
        .await;
        let listed = sink.next().await.unwrap();
        assert_eq!(listed.revision, Some(41));
        let FrontendEvent::ProductsList { products } = listed.payload else {
            panic!("expected list");
        };
        assert!(products.iter().any(|entry| entry.id == product.id));

        products::handle_set_product_default_model(
            context(&services, &sink),
            (FrontendRequest::SetProductDefaultModel {
                product_id: "missing".to_owned(),
                model: None,
            })
            .try_into()
            .unwrap(),
        )
        .await;
        let error = sink.next().await.unwrap();
        assert!(matches!(error.payload, FrontendEvent::WorkError { .. }));
        assert_eq!(error.revision, None);
        assert_eq!(services.current_work_revision(), 41);
        assert_eq!(services.publications.lock().unwrap().len(), 1);
        sink.close();
        assert!(sink.next().await.is_none());
    }
}
