//! Typed host client. Only an explicit disabled-by-flag response selects fallback.

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};
use anyhow::{Context, Result, bail};
use boss_protocol::{HostSnapshot, WrapperPushOutcome};
use boss_protocol_client_convert::{host_from_proto, wrapper_push_from_proto};
use boss_protocol_client_operator::v1::{self as proto, settings_service_client::SettingsServiceClient};
use std::path::Path;

pub(crate) enum HostCommand {
    List(bool),
    Get(String),
    Add(proto::AddHostRequest),
    Probe(String),
    Remove(String),
    SetEnabled(String, bool),
    Tags(String, Vec<String>, Vec<String>),
}

pub(crate) struct HostReply {
    pub hosts: Vec<HostSnapshot>,
    pub wrapper_push: Option<WrapperPushOutcome>,
}

impl HostReply {
    fn one(host: Option<proto::Host>, wrapper_push: Option<proto::WrapperPushOutcome>) -> Result<Self> {
        Ok(Self {
            hosts: host.into_iter().map(host_from_proto).collect(),
            wrapper_push: wrapper_push.map(wrapper_push_from_proto).transpose()?,
        })
    }

    pub fn required_host(mut self) -> Result<(HostSnapshot, Option<WrapperPushOutcome>)> {
        Ok((
            self.hosts.pop().context("engine response is missing host")?,
            self.wrapper_push,
        ))
    }
}

pub(crate) async fn call(
    socket: &Option<String>,
    state_root: Option<&Path>,
    command: HostCommand,
) -> Result<Option<HostReply>> {
    let api = ApiClient::connect_for_state(socket, state_root, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let provisioning = matches!(command, HostCommand::Add(_) | HostCommand::Probe(_));
    macro_rules! rpc {
        ($name:literal, $method:ident, $body:expr, $convert:expr) => {{
            let body = $body;
            match api
                .call_domain_outcome(concat!("/boss.client.v1.SettingsService/", $name), || {
                    let mut client = client.clone();
                    let body = body.clone();
                    async move { client.$method(request(body)).await }
                })
                .await?
            {
                ApiCallOutcome::Ok(response) => ($convert)(response.into_inner()).map(Some),
                ApiCallOutcome::DisabledByFlag { flag, message } => {
                    if flag != "client_operator_api" && !(provisioning && flag == "operator_host_provisioning") {
                        bail!("{message}");
                    }
                    Ok(None)
                }
            }
        }};
    }
    match command {
        HostCommand::List(only_enabled) => rpc!(
            "ListHosts",
            list_hosts,
            proto::ListHostsRequest { only_enabled },
            |reply: proto::ListHostsResponse| Ok(HostReply {
                hosts: reply.hosts.into_iter().map(host_from_proto).collect(),
                wrapper_push: None
            })
        ),
        HostCommand::Get(id) => rpc!(
            "GetHost",
            get_host,
            proto::GetHostRequest { id },
            |reply: proto::GetHostResponse| HostReply::one(reply.host, None)
        ),
        HostCommand::Add(body) => rpc!("AddHost", add_host, body, |reply: proto::AddHostResponse| {
            HostReply::one(reply.host, reply.wrapper_push)
        }),
        HostCommand::Probe(id) => rpc!(
            "ProbeHost",
            probe_host,
            proto::ProbeHostRequest { id },
            |reply: proto::ProbeHostResponse| {
                let push = reply.wrapper_push.context("engine response is missing wrapper_push")?;
                HostReply::one(reply.host, Some(push))
            }
        ),
        HostCommand::Remove(id) => rpc!(
            "RemoveHost",
            remove_host,
            proto::RemoveHostRequest { id },
            |_reply: proto::RemoveHostResponse| HostReply::one(None, None)
        ),
        HostCommand::SetEnabled(id, enabled) => rpc!(
            "SetHostEnabled",
            set_host_enabled,
            proto::SetHostEnabledRequest { id, enabled },
            |reply: proto::SetHostEnabledResponse| HostReply::one(reply.host, None)
        ),
        HostCommand::Tags(id, add, remove) => rpc!(
            "UpdateHostTags",
            update_host_tags,
            proto::UpdateHostTagsRequest { id, add, remove },
            |reply: proto::UpdateHostTagsResponse| HostReply::one(reply.host, None)
        ),
    }
}
