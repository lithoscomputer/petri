//! A job image's registry credential reaches any provider that says it pulls
//! with one, and every other provider refuses it by name.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use executor::{AcquireContext, Executor, MapSecrets, NoProgress, Retention, ScopeSpec};
use executor_sandbox::{RoutingExecutor, SandboxOptions};
use ir::{RegistryCredentials, RuntimeSpec, RuntimeTarget, ScopeId};
use sandbox_driver::{
    Activation, ContainerField, Descriptor, Error, Health, LabelFilter, PluginLocation, Provider,
    ProviderFactory, ProviderKind, ProviderSchemas, Sandbox, SandboxId, SandboxSummary,
    WorkloadAdmission,
};
use sandbox_driver_testing::FakeProvider;
use testkit::RunDir;
use testkit::in_process::{HostFactory, catalog};

/// The in-memory fake, describing itself as a provider that pulls the
/// workload image with a credential (or not), and recording what each create
/// received. It stands in for the `docker` kind, where the test catalog
/// places container scopes, with none of Docker's code.
#[derive(Clone)]
struct Registry {
    fake:              FakeProvider,
    image_credentials: bool,
    created:           Arc<Mutex<Vec<Created>>>,
}

/// The credential name a create's spec carried, and the value it resolved to.
type Created = (Option<String>, Option<String>);

struct Runtime {
    registry: Registry,
    inner:    Arc<dyn Provider>,
}

#[async_trait]
impl ProviderFactory for Registry {
    async fn discover(&self, location: &PluginLocation) -> Result<ProviderSchemas, Error> {
        Ok(schemas(self.fake.discover(location).await?))
    }

    async fn activate(&self, activation: Activation) -> Result<Arc<dyn Provider>, Error> {
        Ok(Arc::new(Runtime {
            registry: self.clone(),
            inner:    self.fake.activate(activation).await?,
        }))
    }
}

#[async_trait]
impl Provider for Runtime {
    async fn describe(&self) -> Result<Descriptor, Error> {
        let mut descriptor = self.inner.describe().await?;
        descriptor.schemas = schemas(descriptor.schemas);
        descriptor.capabilities.image_credentials = self.registry.image_credentials;
        descriptor
            .capabilities
            .container_fields
            .insert(ContainerField::Init);
        Ok(descriptor)
    }

    async fn health(&self) -> Result<Health, Error> {
        self.inner.health().await
    }

    async fn create(&self, mut admission: WorkloadAdmission) -> Result<Box<dyn Sandbox>, Error> {
        let name = admission.spec.credential.take();
        let value = name
            .as_ref()
            .and_then(|name| admission.credentials.values().get(name))
            .cloned();
        self.registry.created.lock().unwrap().push((name, value));
        // The fake itself honours neither.
        admission.spec.container = None;
        self.inner.create(admission).await
    }

    async fn attach(&self, id: &SandboxId) -> Result<Box<dyn Sandbox>, Error> {
        self.inner.attach(id).await
    }

    async fn list(&self, filter: &LabelFilter) -> Result<Vec<SandboxSummary>, Error> {
        self.inner.list(filter).await
    }

    async fn destroy(&self, id: &SandboxId) -> Result<(), Error> {
        self.inner.destroy(id).await
    }

    async fn shutdown(&self) -> Result<(), Error> {
        self.inner.shutdown().await
    }
}

fn schemas(mut schemas: ProviderSchemas) -> ProviderSchemas {
    schemas.kind = ProviderKind::try_new("docker").expect("kind");
    schemas
}

fn private_image_scope() -> ScopeSpec {
    let mut runtime = RuntimeSpec::container("registry.example/private:1");
    if let RuntimeTarget::Container { credentials, .. } = &mut runtime.target {
        *credentials = Some(RegistryCredentials {
            username:        "robot".into(),
            password_secret: "REGISTRY_PASSWORD".into(),
        });
    }
    ScopeSpec::new(ScopeId::new(0), "private-image").with_runtime(runtime)
}

async fn acquire(image_credentials: bool) -> (Result<(), String>, Registry) {
    let registry = Registry {
        fake: FakeProvider::new(),
        image_credentials,
        created: Arc::default(),
    };
    let dir = RunDir::new("image-credential");
    let router = RoutingExecutor::with_catalog(
        catalog(
            Arc::new(HostFactory::default()),
            Some(Arc::new(registry.clone())),
        ),
        dir.path(),
        Retention::Never,
        SandboxOptions::default(),
    );
    let secrets = MapSecrets::new(BTreeMap::from([(
        "REGISTRY_PASSWORD".into(),
        "s3cret".into(),
    )]));
    let ctx = AcquireContext::new(Arc::new(secrets), Arc::new(NoProgress));
    let result = router
        .acquire(&private_image_scope(), &ctx)
        .await
        .map(drop)
        .map_err(|error| error.to_string());
    (result, registry)
}

#[tokio::test]
async fn a_provider_that_pulls_with_a_credential_receives_the_job_images() {
    let (result, registry) = acquire(true).await;
    result.expect("the provider accepts the credential");
    let created = registry.created.lock().unwrap().clone();
    let [(Some(name), Some(value))] = created.as_slice() else {
        panic!("one create carrying the credential: {created:?}");
    };
    assert!(name.starts_with("petri-"), "a run-scoped name: {name}");
    let value: serde_json::Value = serde_json::from_str(value).expect("a JSON credential");
    assert_eq!(
        value,
        serde_json::json!({"username": "robot", "password": "s3cret"})
    );
}

#[tokio::test]
async fn a_provider_without_image_credentials_refuses_the_field_by_name() {
    let (result, registry) = acquire(false).await;
    let error = result.expect_err("refused at admission");
    assert!(error.contains("credential"), "{error}");
    assert!(
        registry.created.lock().unwrap().is_empty(),
        "admission refuses before create"
    );
}
