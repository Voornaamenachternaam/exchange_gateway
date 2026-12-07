// src/ews.rs
use crate::attachment::{
    parse_create_attachment_request, parse_delete_attachment_request, parse_get_attachment_request,
    render_create_attachment_response, render_file_attachment_xml, render_get_attachment_response,
};
use crate::auth::AuthOutcome;
use crate::calendar::{
    extract_ews_field, extract_ews_fields, parse_ews_attendees, parse_ews_calendar_item,
    parse_ews_recurrence, parse_ics_event, render_ics,
};
// CarddavClient import removed - type inferred via usage
use crate::vcard::{self, Vcard, parse_vcard_from_data};

use crate::delegate_ews::DelegateEwsHandler;
use crate::directory::Contact;
use crate::ews_folders::{
    DistinguishedFolder, folder_id_for, render_folder_hierarchy_creates, render_folder_xml,
    render_root_and_children, resolve_folder_id, validate_folder_request,
};
use crate::ews_update::{apply_field_changes, parse_item_changes};

use crate::jmap::{JmapClient, QueryCalendarEventsParams, SetCalendarEventParams};
use crate::models::AppState;

use crate::notifications::{
    NotificationEvent, PushConfig, PushDelivery, PushDeliveryStatus, PushNotifier, SubscriptionKind,
};
use crate::permission::{PermissionContext, PermissionEnforcement};
use crate::protocol_fixtures::{EWS_MSG_NS, EWS_TYPE_NS};
use crate::room::{
    parse_get_rooms_request, render_get_room_lists_response, render_get_rooms_response,
};
use crate::storage::EwsItemRow;
use crate::sync::generate_server_id;
use crate::util::{
    canonicalize_username, format_ews_datetime, nfc, normalize_username, resolve_xml_reference,
    xml_escape,
};
use crate::version;
use anyhow::anyhow;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use chrono::{Datelike, Utc};
use const_hex;
use itertools::Itertools;
use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::Event;
use roxmltree;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tracing::warn;

#[derive(Clone)]
pub(crate) struct AuthContext {
    pub(crate) username: String,
    pub(crate) password: SecretString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemShape {
    IdOnly,
    Default,
    AllProperties,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EwsAction {
    GetFolder,
    FindFolder,
    FindItem,
    GetItem,
    GetUserAvailability,
    SyncFolderItems,
    SyncFolderHierarchy,
    Subscribe,
    Unsubscribe,
    GetEvents,
    GetStreamingEvents,
    CreateItem,
    UpdateItem,
    DeleteItem,
    SendItem,
    MoveItem,
    CopyItem,
    ResolveNames,
    GetUserOofSettings,
    SetUserOofSettings,
    GetServiceConfiguration,
    GetServerTimeZones,
    GetFolderInfo,
    GetMailTips,
    FindPeople,
    GetConversationItems,
    ConvertId,
    GetRoomLists,
    GetRooms,
    GetDelegate,
    AddDelegate,
    RemoveDelegate,
    UpdateDelegate,
    GetUserPhoto,
    SetUserPhoto,
    MarkAsJunk,
    GetAppManifests,
    GetAppMarketplaceUrl,
    InstallApp,
    UninstallApp,
    GetClientAccessToken,
    GetReminders,
    PerformReminderAction,
    GetPersona,
    CreateAttachment,
    GetAttachment,
    DeleteAttachment,
    GetUserConfiguration,
    CreateFolder,
    UpdateFolder,
    MoveFolder,
    CopyFolder,
    DeleteFolder,
    EmptyFolder,
    MarkAllItemsAsRead,
    FindConversation,
    ExpandDL,
    GetUserRetentionPolicyTags,
    GetSearchableMailboxes,
    GetSharingMetadata,
    GetSharingFolder,
    RefreshSharingFolder,
    GetMessageTrackingReport,
    SetUserConfiguration,
    UpdateUserConfiguration,
    DeleteUserConfiguration,
    UploadItems,
    ExportItems,
}

impl EwsAction {
    /// Returns true if this action may include `IncludeMimeContent` in requests.
    /// The gateway does not validate MIME content; if the element is present,
    /// it is ignored. The method name is retained for historical compatibility.
    const fn requires_mime_validation(&self) -> bool {
        matches!(self, EwsAction::FindItem | EwsAction::SyncFolderItems)
    }

    pub(crate) const fn response_message_name(&self) -> &'static str {
        match self {
            EwsAction::GetFolder => "GetFolderResponseMessage",
            EwsAction::FindFolder => "FindFolderResponseMessage",
            EwsAction::FindItem => "FindItemResponseMessage",
            EwsAction::GetItem => "GetItemResponseMessage",
            EwsAction::GetUserAvailability => "GetUserAvailabilityResponseMessage",
            EwsAction::SyncFolderItems => "SyncFolderItemsResponseMessage",
            EwsAction::SyncFolderHierarchy => "SyncFolderHierarchyResponseMessage",
            EwsAction::Subscribe => "SubscribeResponseMessage",
            EwsAction::Unsubscribe => "UnsubscribeResponseMessage",
            EwsAction::GetEvents => "GetEventsResponseMessage",
            EwsAction::GetStreamingEvents => "GetStreamingEventsResponseMessage",
            EwsAction::CreateItem => "CreateItemResponseMessage",
            EwsAction::UpdateItem => "UpdateItemResponseMessage",
            EwsAction::DeleteItem => "DeleteItemResponseMessage",
            EwsAction::SendItem => "SendItemResponseMessage",
            EwsAction::MoveItem => "MoveItemResponseMessage",
            EwsAction::CopyItem => "CopyItemResponseMessage",
            EwsAction::ResolveNames => "ResolveNamesResponseMessage",
            EwsAction::GetUserOofSettings => "GetUserOofSettingsResponseMessage",
            EwsAction::SetUserOofSettings => "SetUserOofSettingsResponseMessage",
            EwsAction::GetServiceConfiguration => "GetServiceConfigurationResponseMessage",
            EwsAction::GetServerTimeZones => "GetServerTimeZonesResponseMessage",
            EwsAction::GetFolderInfo => "GetFolderInfoResponseMessage",
            EwsAction::GetMailTips => "GetMailTipsResponseMessage",
            EwsAction::FindPeople => "FindPeopleResponseMessage",
            EwsAction::GetConversationItems => "GetConversationItemsResponseMessage",
            EwsAction::ConvertId => "ConvertIdResponseMessage",
            EwsAction::GetRoomLists => "GetRoomListsResponseMessage",
            EwsAction::GetRooms => "GetRoomsResponseMessage",
            EwsAction::GetDelegate => "GetDelegateResponseMessage",
            EwsAction::AddDelegate => "AddDelegateResponseMessage",
            EwsAction::RemoveDelegate => "RemoveDelegateResponseMessage",
            EwsAction::UpdateDelegate => "UpdateDelegateResponseMessage",
            EwsAction::GetUserPhoto => "GetUserPhotoResponseMessage",
            EwsAction::SetUserPhoto => "SetUserPhotoResponseMessage",
            EwsAction::MarkAsJunk => "MarkAsJunkResponseMessage",
            EwsAction::GetAppManifests => "GetAppManifestsResponseMessage",
            EwsAction::GetAppMarketplaceUrl => "GetAppMarketplaceUrlResponseMessage",
            EwsAction::InstallApp => "InstallAppResponseMessage",
            EwsAction::UninstallApp => "UninstallAppResponseMessage",
            EwsAction::GetClientAccessToken => "GetClientAccessTokenResponseMessage",
            EwsAction::GetReminders => "GetRemindersResponseMessage",
            EwsAction::PerformReminderAction => "PerformReminderActionResponseMessage",
            EwsAction::GetPersona => "GetPersonaResponseMessage",
            EwsAction::CreateAttachment => "CreateAttachmentResponseMessage",
            EwsAction::GetAttachment => "GetAttachmentResponseMessage",
            EwsAction::DeleteAttachment => "DeleteAttachmentResponseMessage",
            EwsAction::GetUserConfiguration => "GetUserConfigurationResponseMessage",
            EwsAction::CreateFolder => "CreateFolderResponseMessage",
            EwsAction::UpdateFolder => "UpdateFolderResponseMessage",
            EwsAction::MoveFolder => "MoveFolderResponseMessage",
            EwsAction::CopyFolder => "CopyFolderResponseMessage",
            EwsAction::DeleteFolder => "DeleteFolderResponseMessage",
            EwsAction::EmptyFolder => "EmptyFolderResponseMessage",
            EwsAction::MarkAllItemsAsRead => "MarkAllItemsAsReadResponseMessage",
            EwsAction::FindConversation => "FindConversationResponseMessage",
            EwsAction::ExpandDL => "ExpandDLResponseMessage",
            EwsAction::GetUserRetentionPolicyTags => "GetUserRetentionPolicyTagsResponseMessage",
            EwsAction::GetSearchableMailboxes => "GetSearchableMailboxesResponseMessage",
            EwsAction::GetSharingMetadata => "GetSharingMetadataResponseMessage",
            EwsAction::GetSharingFolder => "GetSharingFolderResponseMessage",
            EwsAction::RefreshSharingFolder => "RefreshSharingFolderResponseMessage",
            EwsAction::GetMessageTrackingReport => "GetMessageTrackingReportResponseMessage",
            EwsAction::SetUserConfiguration => "SetUserConfigurationResponseMessage",
            EwsAction::UpdateUserConfiguration => "UpdateUserConfigurationResponseMessage",
            EwsAction::DeleteUserConfiguration => "DeleteUserConfigurationResponseMessage",
            EwsAction::UploadItems => "UploadItemsResponseMessage",
            EwsAction::ExportItems => "ExportItemsResponseMessage",
        }
    }
}

fn validate_schema(action: &EwsAction, xml: &str) -> Result<(), &'static str> {
    if !xml.contains("Envelope") || !xml.contains("Body") {
        return Err("Missing SOAP Envelope or Body");
    }
    if !xml.contains(EWS_MSG_NS) && !xml.contains("xmlns:m=") {
        return Err("Missing EWS messages namespace");
    }

    // Note: IncludeMimeContent is allowed but will be ignored. We don't include
    // MIME content in responses to keep payloads small. This is acceptable per
    // MS-OXWSCORE which allows servers to omit optional elements.
    if action.requires_mime_validation() && xml.contains("IncludeMimeContent") {
        tracing::debug!(
            action = ?action,
            "Client requested IncludeMimeContent; it will be ignored"
        );
    }

    Ok(())
}

pub(crate) fn operation_error_response(
    action: &EwsAction,
    code: &str,
    message: &str,
    status: StatusCode,
) -> Response {
    // `GetUserPhoto`/`SetUserPhoto` are the operations whose RESPONSE ELEMENT
    // *is* the response message type ([MS-OXWSCONT] §3.1.4.7.2.2 /
    // §3.1.4.8.2.2), so the generic `<ResponseMessages>` wrapper below is
    // off-schema for them — including on the pre-dispatch error paths.
    if matches!(action, EwsAction::GetUserPhoto | EwsAction::SetUserPhoto) {
        let name = if matches!(action, EwsAction::GetUserPhoto) {
            "GetUserPhoto"
        } else {
            "SetUserPhoto"
        };
        return direct_response_error(name, code, Some(message), status);
    }
    let resp_msg = action.response_message_name();
    let inner = format!(
        r#"<m:{resp_msg} ResponseClass="Error" xmlns:m="{msg_ns}" xmlns:t="{type_ns}"><m:MessageText>{}</m:MessageText><m:ResponseCode>{}</m:ResponseCode><m:DescriptiveLinkKey>0</m:DescriptiveLinkKey></m:{resp_msg}>"#,
        xml_escape(message),
        xml_escape(code),
        resp_msg = resp_msg,
        msg_ns = EWS_MSG_NS,
        type_ns = EWS_TYPE_NS
    );
    let prefix = &resp_msg[..resp_msg.len().saturating_sub("ResponseMessage".len())];
    let body = format!(
        r#"<m:{}Response xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages>{}</m:ResponseMessages></m:{}Response>"#,
        prefix, EWS_MSG_NS, EWS_TYPE_NS, inner, prefix
    );
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>{svi}</s:Header>
  <s:Body>{body}</s:Body>
</s:Envelope>"#,
        svi = version::current().render_ews_header(EWS_TYPE_NS),
        body = body
    );
    ews_response(status, xml)
}

/// `SetUserOofSettings` errors use the operation's OWN response shape: a single
/// `<m:ResponseMessage>` that is a DIRECT child of `<m:SetUserOofSettingsResponse>`
/// ([MS-OXWOOF] §3.1.4.2.3.1) — not the `<m:SetUserOofSettingsResponseMessage>`
/// inside `<m:ResponseMessages>` that the generic renderer produces, which is
/// off-schema for this operation.
fn set_user_oof_error_response(code: &str, message: &str) -> Response {
    let inner = format!(
        r#"<m:SetUserOofSettingsResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessage ResponseClass="Error">
    <m:MessageText>{}</m:MessageText>
    <m:ResponseCode>{}</m:ResponseCode>
    <m:DescriptiveLinkKey>0</m:DescriptiveLinkKey>
  </m:ResponseMessage>
</m:SetUserOofSettingsResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(message),
        xml_escape(code)
    );
    soap_ok(inner)
}

fn ews_response(status: StatusCode, xml: String) -> Response {
    (status, [("Content-Type", "text/xml; charset=utf-8")], xml).into_response()
}

pub async fn handle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !state.cfg.forwarded_https_ok(&headers) {
        return soap_fault(
            "ErrorInvalidRequest",
            &format!("{} must be https", state.cfg.trusted_proxy_header),
            StatusCode::BAD_REQUEST,
        );
    }
    let mut auth = match parse_basic_auth(&headers) {
        Some(a) => a,
        None => return unauthorized(),
    };
    let raw_username = auth.username.clone();
    auth.username = canonicalize_username(&auth.username, &state.cfg.mail_domain);
    if auth.username != raw_username {
        tracing::info!(
            raw_username = %raw_username,
            canonical_username = %auth.username,
            "Username domain canonicalized to GATEWAY_MAIL_DOMAIN"
        );
    }
    // Verify credentials early to avoid unnecessary processing. A backend
    // outage maps to a retryable server error rather than a 401, so Outlook
    // does not re-prompt for a password — AUDIT.md §17.
    match state
        .auth_verifier
        .verify_outcome(&auth.username, auth.password.expose_secret())
        .await
    {
        AuthOutcome::Verified => {}
        AuthOutcome::InvalidCredentials => {
            tracing::debug!("EWS authentication failed for user: {}", auth.username);
            return unauthorized();
        }
        AuthOutcome::BackendUnavailable => {
            tracing::warn!(
                "EWS authentication backend unavailable for user: {}",
                auth.username
            );
            return ews_backend_unavailable();
        }
    }
    let Some(action) = detect_action(&body) else {
        return soap_fault(
            "ErrorInvalidRequest",
            "Could not detect EWS action from SOAP request body",
            StatusCode::BAD_REQUEST,
        );
    };
    if let Err(e) = validate_schema(&action, &body) {
        return operation_error_response(
            &action,
            "ErrorSchemaValidation",
            e,
            StatusCode::BAD_REQUEST,
        );
    }
    match action {
        EwsAction::GetFolder => handle_get_folder(&state, &auth, &body).await,
        EwsAction::FindFolder => handle_find_folder(&state, &auth, &body).await,
        EwsAction::FindItem => handle_find_item(&state, &auth, &body).await,
        EwsAction::GetItem => handle_get_item(&state, &auth, &body).await,
        EwsAction::GetUserAvailability => handle_get_user_availability(&state, &auth, &body).await,
        EwsAction::SyncFolderItems => handle_sync_folder_items(&state, &auth, &body).await,
        EwsAction::SyncFolderHierarchy => handle_sync_folder_hierarchy(&state, &auth, &body).await,
        EwsAction::Subscribe => handle_subscribe(&state, &auth, &body).await,
        EwsAction::Unsubscribe => handle_unsubscribe(&state, &auth, &body).await,
        EwsAction::GetEvents => handle_get_events(&state, &auth, &body).await,
        EwsAction::GetStreamingEvents => handle_get_streaming_events(state, auth, body).await,
        EwsAction::CreateItem => handle_create_item(&state, &auth, &body).await,
        EwsAction::UpdateItem => handle_update_item(&state, &auth, &body).await,
        EwsAction::DeleteItem => handle_delete_item(&state, &auth, &body).await,
        EwsAction::SendItem => handle_send_item(&state, &auth, &body).await,
        EwsAction::MoveItem => handle_move_item(&state, &auth, &body).await,
        EwsAction::CopyItem => handle_copy_item(&state, &auth, &body).await,
        EwsAction::ResolveNames => handle_resolve_names(&state, &auth, &body).await,
        EwsAction::GetUserOofSettings => handle_get_user_oof_settings(&state, &auth, &body).await,
        EwsAction::SetUserOofSettings => handle_set_user_oof_settings(&state, &auth, &body).await,
        EwsAction::GetServiceConfiguration => handle_get_service_configuration(&state).await,
        EwsAction::GetServerTimeZones => handle_get_server_time_zones(&body).await,
        EwsAction::GetFolderInfo => handle_get_folder_info().await,
        EwsAction::GetMailTips => handle_get_mail_tips(&state, &auth, &body).await,
        EwsAction::FindPeople => handle_find_people(&state, &auth, &body).await,
        EwsAction::GetConversationItems => {
            handle_get_conversation_items(&state, &auth, &body).await
        }
        EwsAction::ConvertId => handle_convert_id(&auth, &body).await,
        EwsAction::GetRoomLists => handle_get_room_lists(&state, &auth).await,
        EwsAction::GetRooms => handle_get_rooms(&state, &auth, &body).await,
        EwsAction::GetDelegate => handle_get_delegate(&state, &auth).await,
        EwsAction::AddDelegate => handle_add_delegate(&state, &auth, &body).await,
        EwsAction::RemoveDelegate => handle_remove_delegate(&state, &auth, &body).await,
        EwsAction::UpdateDelegate => handle_update_delegate(&state, &auth, &body).await,
        EwsAction::GetUserPhoto => handle_get_user_photo(&state, &auth, &body).await,
        EwsAction::SetUserPhoto => handle_set_user_photo(&state, &auth, &body).await,
        EwsAction::MarkAsJunk => handle_mark_as_junk(&state, &auth, &body).await,
        EwsAction::GetAppManifests => handle_get_app_manifests().await,
        EwsAction::GetAppMarketplaceUrl => handle_get_app_marketplace_url().await,
        EwsAction::InstallApp => handle_install_app().await,
        EwsAction::UninstallApp => handle_uninstall_app().await,
        EwsAction::GetClientAccessToken => {
            handle_get_client_access_token(&state, &auth, &body).await
        }
        EwsAction::GetReminders => handle_get_reminders(&state, &auth, &body).await,
        EwsAction::PerformReminderAction => {
            handle_perform_reminder_action(&state, &auth, &body).await
        }
        EwsAction::GetPersona => handle_get_persona(&state, &auth, &body).await,
        EwsAction::CreateAttachment => handle_create_attachment(&state, &auth, &body).await,
        EwsAction::GetAttachment => handle_get_attachment(&state, &auth, &body).await,
        EwsAction::DeleteAttachment => handle_delete_attachment(&state, &auth, &body).await,
        EwsAction::GetUserConfiguration => {
            handle_get_user_configuration(&state, &auth, &body).await
        }
        EwsAction::CreateFolder => {
            crate::ews_folder_ops::handle_create_folder(&state, &auth, &body).await
        }
        EwsAction::UpdateFolder => {
            crate::ews_folder_ops::handle_update_folder(&state, &auth, &body).await
        }
        EwsAction::MoveFolder => {
            crate::ews_folder_ops::handle_move_folder(&state, &auth, &body).await
        }
        EwsAction::CopyFolder => {
            crate::ews_folder_ops::handle_copy_folder(&state, &auth, &body).await
        }
        EwsAction::DeleteFolder => {
            crate::ews_folder_ops::handle_delete_folder(&state, &auth, &body).await
        }
        EwsAction::EmptyFolder => {
            crate::ews_folder_ops::handle_empty_folder(&state, &auth, &body).await
        }
        EwsAction::MarkAllItemsAsRead => {
            crate::ews_folder_ops::handle_mark_all_items_as_read(&state, &auth, &body).await
        }
        EwsAction::FindConversation => {
            crate::ews_folder_ops::handle_find_conversation(&state, &auth, &body).await
        }
        EwsAction::ExpandDL => crate::ews_folder_ops::handle_expand_dl(&state, &auth, &body).await,
        EwsAction::GetUserRetentionPolicyTags => {
            crate::ews_folder_ops::handle_get_user_retention_policy_tags(&auth).await
        }
        EwsAction::GetSearchableMailboxes => {
            crate::ews_folder_ops::handle_get_searchable_mailboxes(&state, &auth, &body).await
        }
        EwsAction::GetSharingMetadata => {
            crate::ews_folder_ops::handle_get_sharing_metadata(&auth).await
        }
        EwsAction::GetSharingFolder => {
            crate::ews_folder_ops::handle_get_sharing_folder(&auth).await
        }
        EwsAction::RefreshSharingFolder => {
            crate::ews_folder_ops::handle_refresh_sharing_folder(&auth).await
        }
        EwsAction::GetMessageTrackingReport => {
            crate::ews_folder_ops::handle_get_message_tracking_report(&auth).await
        }
        EwsAction::SetUserConfiguration | EwsAction::UpdateUserConfiguration => {
            crate::ews_folder_ops::handle_set_user_configuration(&state, &auth, &body, action).await
        }
        EwsAction::DeleteUserConfiguration => {
            crate::ews_folder_ops::handle_delete_user_configuration(&state, &auth, &body).await
        }
        EwsAction::UploadItems => crate::ews_folder_ops::handle_upload_items(&auth).await,
        EwsAction::ExportItems => crate::ews_folder_ops::handle_export_items(&auth).await,
    }
}

fn parse_basic_auth(headers: &HeaderMap) -> Option<AuthContext> {
    let auth = headers.get("authorization")?.to_str().ok()?;
    let auth = auth.trim();
    if !auth
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("basic "))
    {
        return None;
    }
    let b64 = auth[6..].trim();
    let mut decoded = zeroize::Zeroizing::new(Vec::new());
    STANDARD.decode_vec(b64.as_bytes(), decoded.as_mut()).ok()?;
    let creds = zeroize::Zeroizing::new(std::str::from_utf8(&decoded).ok()?.to_owned());
    let idx = creds.find(':')?;
    let raw_user = creds[..idx].to_string();
    // Strip domain prefix like "EXAMPLE\user" → "user"
    let user = normalize_username(&raw_user).to_string();
    let pass = SecretString::from(creds[idx + 1..].to_string());
    Some(AuthContext {
        username: user,
        password: pass,
    })
}

pub(crate) fn detect_action(xml: &str) -> Option<EwsAction> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().local_name();
                return Some(match name.as_ref() {
                    "GetFolder" => EwsAction::GetFolder,
                    "FindFolder" => EwsAction::FindFolder,
                    "FindItem" => EwsAction::FindItem,
                    "GetItem" => EwsAction::GetItem,
                    "GetUserAvailabilityRequest" => EwsAction::GetUserAvailability,
                    "SyncFolderItems" => EwsAction::SyncFolderItems,
                    "SyncFolderHierarchy" => EwsAction::SyncFolderHierarchy,
                    "Subscribe" => EwsAction::Subscribe,
                    "Unsubscribe" => EwsAction::Unsubscribe,
                    "GetEvents" => EwsAction::GetEvents,
                    "GetStreamingEvents" => EwsAction::GetStreamingEvents,
                    "CreateItem" => EwsAction::CreateItem,
                    "UpdateItem" => EwsAction::UpdateItem,
                    "DeleteItem" => EwsAction::DeleteItem,
                    "SendItem" => EwsAction::SendItem,
                    "MoveItem" => EwsAction::MoveItem,
                    "ResolveNames" => EwsAction::ResolveNames,
                    "GetUserOofSettingsRequest" => EwsAction::GetUserOofSettings,
                    "SetUserOofSettingsRequest" => EwsAction::SetUserOofSettings,
                    "GetServiceConfiguration" => EwsAction::GetServiceConfiguration,
                    "GetServerTimeZones" => EwsAction::GetServerTimeZones,
                    "GetFolderInfo" => EwsAction::GetFolderInfo,
                    "GetMailTips" => EwsAction::GetMailTips,
                    "FindPeople" => EwsAction::FindPeople,
                    "GetConversationItems" => EwsAction::GetConversationItems,
                    "ConvertId" => EwsAction::ConvertId,
                    "GetRoomLists" => EwsAction::GetRoomLists,
                    "GetRooms" => EwsAction::GetRooms,
                    "GetDelegate" => EwsAction::GetDelegate,
                    "AddDelegate" => EwsAction::AddDelegate,
                    "RemoveDelegate" => EwsAction::RemoveDelegate,
                    "UpdateDelegate" => EwsAction::UpdateDelegate,
                    "GetUserPhoto" => EwsAction::GetUserPhoto,
                    "SetUserPhoto" => EwsAction::SetUserPhoto,
                    "MarkAsJunk" => EwsAction::MarkAsJunk,
                    "GetAppManifests" => EwsAction::GetAppManifests,
                    "GetAppMarketplaceUrl" => EwsAction::GetAppMarketplaceUrl,
                    "InstallApp" => EwsAction::InstallApp,
                    "UninstallApp" => EwsAction::UninstallApp,
                    "GetClientAccessToken" => EwsAction::GetClientAccessToken,
                    "GetReminders" => EwsAction::GetReminders,
                    "PerformReminderAction" => EwsAction::PerformReminderAction,
                    "GetPersona" => EwsAction::GetPersona,
                    "CreateAttachment" => EwsAction::CreateAttachment,
                    "GetAttachment" => EwsAction::GetAttachment,
                    "DeleteAttachment" => EwsAction::DeleteAttachment,
                    "GetUserConfiguration" => EwsAction::GetUserConfiguration,
                    "CreateFolder" => EwsAction::CreateFolder,
                    "UpdateFolder" => EwsAction::UpdateFolder,
                    "MoveFolder" => EwsAction::MoveFolder,
                    "CopyFolder" => EwsAction::CopyFolder,
                    "DeleteFolder" => EwsAction::DeleteFolder,
                    "EmptyFolder" => EwsAction::EmptyFolder,
                    "MarkAllItemsAsRead" => EwsAction::MarkAllItemsAsRead,
                    "FindConversation" => EwsAction::FindConversation,
                    "ExpandDL" => EwsAction::ExpandDL,
                    "GetUserRetentionPolicyTags" => EwsAction::GetUserRetentionPolicyTags,
                    "GetSearchableMailboxes" => EwsAction::GetSearchableMailboxes,
                    "GetSharingMetadata" => EwsAction::GetSharingMetadata,
                    "GetSharingFolder" => EwsAction::GetSharingFolder,
                    "RefreshSharingFolder" => EwsAction::RefreshSharingFolder,
                    "GetMessageTrackingReport" => EwsAction::GetMessageTrackingReport,
                    "SetUserConfiguration" => EwsAction::SetUserConfiguration,
                    "UpdateUserConfiguration" => EwsAction::UpdateUserConfiguration,
                    "DeleteUserConfiguration" => EwsAction::DeleteUserConfiguration,
                    "UploadItems" => EwsAction::UploadItems,
                    "ExportItems" => EwsAction::ExportItems,
                    "CopyItem" => EwsAction::CopyItem,
                    _ => {
                        buf.clear();
                        continue;
                    }
                });
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

fn extract_first_tag_text(xml: &str, tag: &[u8]) -> Option<String> {
    extract_tag_texts(xml, tag).into_iter().next()
}

/// Whether `xml` contains a SELF-CLOSING element (`<tag/>`, any prefix) with
/// the given local name.
///
/// `extract_tag_texts` tracks Start/End pairs, so a self-closing element is
/// invisible to it. Callers that must distinguish "absent" from "present but
/// empty" use this instead of widening the shared extractor: returning
/// `Some("")` for every empty element would, for example, make an empty
/// `<m:Email/>` suppress the `EmailAddress` fallback in `GetUserPhoto`.
fn has_empty_element(xml: &str, tag: &[u8]) -> bool {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) if e.name().local_name().as_ref().as_bytes() == tag => {
                return true;
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
}

/// The raw XML of the first element whose local name is `tag`, from its
/// opening tag through the matching close tag (nesting-aware: same-name
/// children are included, not treated as terminators). `None` when absent.
///
/// `extract_tag_texts` alone cannot pick one element when the same local
/// name nests at several levels — a SOAP envelope's `<s:Body>` contains a
/// response object's `<t:Body>`, and the text scan would return the envelope
/// content. Handlers that need a value owned by one specific object slice
/// out its block first, then extract within it.
fn extract_first_tag_block(xml: &str, tag: &[u8]) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut depth = 0i64;
    let mut block_start = 0usize;
    let mut found = false;
    loop {
        // `buffer_position` reports the end of the last read event, so the
        // position captured before a read is that event's start offset.
        let before = reader.buffer_position() as usize;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if !found && e.name().local_name().as_ref().as_bytes() == tag {
                    found = true;
                    block_start = before;
                }
                if found {
                    depth += 1;
                }
            }
            Ok(Event::End(_)) if found => {
                depth -= 1;
                if depth == 0 {
                    return xml
                        .get(block_start..reader.buffer_position() as usize)
                        .map(str::to_string);
                }
            }
            Ok(Event::Empty(e)) if !found && e.name().local_name().as_ref().as_bytes() == tag => {
                return xml
                    .get(before..reader.buffer_position() as usize)
                    .map(str::to_string);
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Raw XML of EVERY element with local name `tag`, in document order
/// (nesting-aware per occurrence, like [`extract_first_tag_block`]).
/// Every balanced `<tag>…</tag>` (and self-closing `<tag/>`) block, in document
/// order, as the raw source slice of the document.
fn extract_all_tag_blocks_checked(xml: &str, tag: &[u8]) -> Result<Vec<String>, quick_xml::Error> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut depth = 0i64;
    let mut block_start = 0usize;
    let mut inside = false;
    let mut blocks = Vec::new();
    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if !inside && e.name().local_name().as_ref().as_bytes() == tag {
                    inside = true;
                    block_start = before;
                }
                if inside {
                    depth += 1;
                }
            }
            Ok(Event::End(_)) if inside => {
                depth -= 1;
                if depth == 0 {
                    inside = false;
                    if let Some(s) = xml.get(block_start..reader.buffer_position() as usize) {
                        blocks.push(s.to_string());
                    }
                }
            }
            Ok(Event::Empty(e)) if !inside && e.name().local_name().as_ref().as_bytes() == tag => {
                if let Some(s) = xml.get(before..reader.buffer_position() as usize) {
                    blocks.push(s.to_string());
                }
            }
            Ok(Event::Eof) => return Ok(blocks),
            Err(e) => return Err(e),
            _ => {}
        }
        buf.clear();
    }
}

/// Lenient form: a malformed document yields the blocks parsed before the
/// failure. Only for callers whose result is advisory; a caller that ACTS on
/// the blocks must use [`extract_all_tag_blocks_checked`].
fn extract_all_tag_blocks(xml: &str, tag: &[u8]) -> Vec<String> {
    extract_all_tag_blocks_checked(xml, tag).unwrap_or_default()
}

fn extract_tag_texts(xml: &str, tag: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut inside = false;
    let mut value = String::new();
    let mut values = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref().as_bytes() == tag => {
                inside = true;
                value.clear();
            }
            Ok(Event::Text(t)) if inside => value.push_str(t.as_ref()),
            Ok(Event::CData(t)) if inside => value.push_str(t.as_ref()),
            Ok(Event::GeneralRef(r)) if inside => {
                value.push_str(&resolve_xml_reference(r.as_ref()))
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref().as_bytes() == tag => {
                inside = false;
                values.push(std::mem::take(&mut value));
            }
            Ok(Event::Eof) | Err(_) => return values,
            _ => {}
        }
        buf.clear();
    }
}

/// Extract `EmailAddress` text values strictly within `<m:Recipients>`, in
/// document order. A `GetMailTips` request also carries the sender under
/// `<m:SendingAs><t:EmailAddress>`; matching every `EmailAddress` therefore
/// fabricates a spurious `MailTips` entry for the sender. Tracking the
/// `Recipients` element's nesting excludes the `SendingAs` address.
fn extract_recipient_email_addresses(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut recipients_depth = 0u32;
    let mut in_email_address = false;
    let mut current_email = String::new();
    let mut values = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == "Recipients" {
                    recipients_depth += 1;
                } else if name.as_ref() == "EmailAddress" && recipients_depth > 0 {
                    in_email_address = true;
                    current_email.clear();
                }
            }
            Ok(Event::Text(t)) if in_email_address => {
                current_email.push_str(t.as_ref());
            }
            Ok(Event::GeneralRef(r)) if in_email_address => {
                current_email.push_str(&resolve_xml_reference(r.as_ref()));
            }
            Ok(Event::End(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == "EmailAddress" && in_email_address {
                    in_email_address = false;
                    if !current_email.trim().is_empty() {
                        values.push(std::mem::take(&mut current_email));
                    }
                } else if name.as_ref() == "Recipients" && recipients_depth > 0 {
                    recipients_depth -= 1;
                }
            }
            Ok(Event::Eof) | Err(_) => return values,
            _ => {}
        }
        buf.clear();
    }
}

fn extract_first_attr(xml: &str, tag: &[u8], attr: &[u8]) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.name().local_name().as_ref().as_bytes() == tag =>
            {
                for a in e.attributes().flatten() {
                    if a.key.local_name().as_ref().as_bytes() == attr
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        return Some(v.into_owned());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Extract the value of the named attribute from *every* occurrence of `tag`,
/// in document order. Useful for operations that accept a list of repeated
/// elements carrying a single id/attribute (e.g. `GetConversationItems`'
/// `<t:ConversationId Id="…"/>` list). Returns an empty vec when the tag is
/// absent or has no such attribute.
fn extract_first_attrs(xml: &str, tag: &[u8], attr: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut values = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.name().local_name().as_ref().as_bytes() == tag =>
            {
                for a in e.attributes().flatten() {
                    if a.key.local_name().as_ref().as_bytes() == attr
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        values.push(v.into_owned());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return values,
            _ => {}
        }
        buf.clear();
    }
}

fn extract_int(xml: &str, tag: &[u8], default: usize) -> usize {
    extract_first_tag_text(xml, tag)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

/// Extract and translate the EWS search request embedded in a `FindItem` (or
/// related) request body into a JMAP Email/query filter value.
///
/// Two mutually-independent search forms are supported (MS-OXWSSRCH):
///
///   * `QueryString` — an AQS free-text query (e.g. `subject:report`).
///   * `Restriction` — a structured `SearchExpression` subtree.
///
/// When both are present the `Restriction` wins (it is the more specific
/// expression); a present-but-untranslatable `Restriction` does *not* fall
/// through to the `QueryString`. Returns `TranslatedSearch::Unfiltered` when
/// no search constraint is present, `Unsupported` when a constraint is present
/// but cannot be translated, and `Filter(..)` otherwise.
fn extract_ews_search_filter(body: &str) -> crate::ews_search::TranslatedSearch {
    // A structured restriction is more specific than a query string; honour it
    // even when it does not translate, rather than silently substituting the
    // query string or listing the whole mailbox.
    if crate::ews_search::ews_has_restriction(body) {
        return match crate::ews_search::ews_restriction_to_jmap_filter(body) {
            Some(filter) => crate::ews_search::TranslatedSearch::Filter(filter),
            None => crate::ews_search::TranslatedSearch::Unsupported,
        };
    }

    match extract_first_tag_text(body, b"QueryString") {
        Some(query) => match crate::ews_search::ews_aqs_to_jmap_filter(query.trim()) {
            Some(filter) => crate::ews_search::TranslatedSearch::Filter(filter),
            None => crate::ews_search::TranslatedSearch::Unsupported,
        },
        None => crate::ews_search::TranslatedSearch::Unfiltered,
    }
}

/// Extract the DB "owner" key from a username.
///
/// The username must already be canonicalized (domain normalized to
/// `GATEWAY_MAIL_DOMAIN`) before this function is called. Canonicalization
/// is performed at the EAS/EWS entry points so that all downstream code
/// operates on a consistent identity.
pub fn owner_from_username(username: &str) -> &str {
    username
}
fn folder_id_for_owner(owner: &str) -> String {
    folder_id_for(owner, DistinguishedFolder::Calendar)
}

fn changekey_for_item(item: &EwsItemRow) -> String {
    let mut h = Sha256::new();
    h.update(item.server_id.as_bytes());
    if let Some(e) = &item.etag {
        h.update(e.as_bytes());
    }
    let digest = h.finalize();
    const_hex::encode(&digest[..12])
}

fn busy_status_to_ews(value: u8) -> &'static str {
    match value {
        0 => "Free",
        1 => "Tentative",
        3 => "OOF",
        _ => "Busy",
    }
}
fn sensitivity_to_ews(value: u8) -> &'static str {
    match value {
        1 => "Personal",
        2 => "Private",
        3 => "Confidential",
        _ => "Normal",
    }
}

fn derived_meeting_status(item: &crate::calendar::CalendarItem) -> u8 {
    if let Some(v) = item.meeting_status {
        return v;
    }
    let is_meeting = !item.attendees.is_empty();
    let organizer = item
        .organizer_email
        .as_deref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !is_meeting {
        0
    } else if organizer {
        1
    } else {
        3
    }
}

fn derived_response_type(item: &crate::calendar::CalendarItem) -> Option<&'static str> {
    if let Some(v) = item.response_type {
        return Some(match v {
            1 => "Organizer",
            2 => "Tentative",
            3 => "Accept",
            4 => "Decline",
            5 => "NoResponseReceived",
            _ => "Unknown",
        });
    }
    if derived_meeting_status(item) == 1 {
        return Some("Organizer");
    }
    item.attendees.iter().find_map(|a| match a.attendee_status {
        Some(2) => Some("Tentative"),
        Some(3) => Some("Accept"),
        Some(4) => Some("Decline"),
        Some(5) => Some("NoResponseReceived"),
        _ => None,
    })
}

fn extract_requested_change_key(xml: &str) -> Option<String> {
    extract_first_attr(xml, b"ItemId", b"ChangeKey")
}

fn extract_conflict_resolution(xml: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let tag_start = lower.find("updateitem")?;
    let tag_end = lower[tag_start..]
        .find('>')
        .map(|i| tag_start + i)
        .unwrap_or(lower.len());
    let tag_fragment = &lower[tag_start..tag_end];
    let attr_pos = tag_fragment.find("conflictresolution=")?;
    let value_start = attr_pos + "conflictresolution=".len();
    let value_rest = &tag_fragment[value_start..];
    let quote_char = value_rest.chars().next()?;
    let value_rest = &value_rest[quote_char.len_utf8()..];
    let value_end = value_rest.find(quote_char).unwrap_or(value_rest.len());
    Some(value_rest[..value_end].to_string())
}

/// Extract an attribute value from an XML tag's opening element.
///
/// Useful for the attributes Outlook puts directly on the EWS request element,
/// e.g. `<CreateItem SendMeetingInvitationsOrCancellations="SendToAllAndSaveCopy">`.
/// `tag_substr` is matched case-insensitively inside the body; `attr` must be
/// supplied WITHOUT the trailing `=`. Returns the (un-quoted) attribute value
/// preserved in its original case.
fn extract_open_tag_attr(xml: &str, tag_substr: &str, attr: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let tag_start = lower.find(tag_substr)?;
    let tag_end = lower[tag_start..]
        .find('>')
        .map(|i| tag_start + i)
        .unwrap_or(lower.len());
    let tag_fragment = &lower[tag_start..tag_end];
    let needle = format!("{attr}=");
    let attr_pos = tag_fragment.find(&needle)?;
    let value_start = attr_pos + needle.len();
    let value_rest = &tag_fragment[value_start..];
    let quote_char = value_rest.chars().next()?;
    let value_rest = &value_rest[quote_char.len_utf8()..];
    let value_end = value_rest.find(quote_char).unwrap_or(value_rest.len());
    // Recover the original-case value from the un-lower-cased source by offset.
    let offset_in_lower = tag_start + value_start + quote_char.len_utf8();
    Some(xml[offset_in_lower..offset_in_lower + value_end].to_string())
}

fn validate_item_change_key(
    action: &EwsAction,
    body: &str,
    item: &EwsItemRow,
) -> Result<(), Box<Response>> {
    if let Some(requested) = extract_requested_change_key(body) {
        let expected = changekey_for_item(item);
        if requested != expected {
            return Err(operation_error_response(
                action,
                "ErrorIrresolvableConflict",
                "Item ChangeKey does not match the current stored version",
                StatusCode::OK,
            )
            .into());
        }
    }
    Ok(())
}

fn render_ews_attendees(item: &crate::calendar::CalendarItem) -> String {
    let mut required = String::new();
    let mut optional = String::new();
    for attendee in &item.attendees {
        let response = match attendee.attendee_status.unwrap_or(5) {
            3 => "Accept",
            2 => "Tentative",
            4 => "Decline",
            _ => "Unknown",
        };
        let xml = format!(
            r#"<t:Attendee><t:Mailbox><t:Name>{}</t:Name><t:EmailAddress>{}</t:EmailAddress><t:RoutingType>SMTP</t:RoutingType></t:Mailbox><t:ResponseType>{}</t:ResponseType></t:Attendee>"#,
            xml_escape(attendee.name.as_deref().unwrap_or(&attendee.email)),
            xml_escape(&attendee.email),
            response
        );
        if attendee.attendee_type == Some(2) {
            optional.push_str(&xml);
        } else {
            required.push_str(&xml);
        }
    }
    let mut out = String::new();
    if !required.is_empty() {
        let _ = write!(
            out,
            "<t:RequiredAttendees>{}</t:RequiredAttendees>",
            required
        );
    }
    if !optional.is_empty() {
        let _ = write!(
            out,
            "<t:OptionalAttendees>{}</t:OptionalAttendees>",
            optional
        );
    }
    out
}

fn render_ews_categories(item: &crate::calendar::CalendarItem) -> String {
    if item.categories.is_empty() {
        return String::new();
    }
    format!(
        "<t:Categories>{}</t:Categories>",
        item.categories
            .iter()
            .map(|v| format!("<t:String>{}</t:String>", xml_escape(v)))
            .collect::<Vec<_>>()
            .join("")
    )
}

fn ews_calendar_item_type(item: &crate::calendar::CalendarItem) -> &'static str {
    if item.rrule.is_some() {
        "RecurringMaster"
    } else {
        "Single"
    }
}

fn ews_my_response_type(item: &crate::calendar::CalendarItem) -> &'static str {
    derived_response_type(item).unwrap_or("Unknown")
}

fn ews_calendar_event_details_xml(item: &crate::calendar::CalendarItem) -> String {
    let is_private = item.sensitivity.map(|v| v >= 2).unwrap_or(false);
    format!(
        "<t:CalendarEventDetails><t:Subject>{}</t:Subject><t:Location>{}</t:Location><t:IsMeeting>{}</t:IsMeeting><t:IsRecurring>{}</t:IsRecurring><t:IsException>false</t:IsException><t:IsReminderSet>{}</t:IsReminderSet><t:IsPrivate>{}</t:IsPrivate></t:CalendarEventDetails>",
        xml_escape(&item.subject),
        xml_escape(&item.location),
        if item.attendees.is_empty() {
            "false"
        } else {
            "true"
        },
        if item.rrule.is_some() {
            "true"
        } else {
            "false"
        },
        if item.reminder.is_some() {
            "true"
        } else {
            "false"
        },
        if is_private { "true" } else { "false" }
    )
}

fn ews_deleted_occurrences_xml(item: &crate::calendar::CalendarItem) -> String {
    let mut starts = item
        .exceptions
        .iter()
        .filter(|e| e.deleted)
        .map(|e| e.exception_start)
        .collect::<Vec<_>>();
    starts.extend(item.exdates.iter().copied());
    starts.sort();
    starts.dedup();
    if starts.is_empty() {
        return String::new();
    }
    format!(
        "<t:DeletedOccurrences>{}</t:DeletedOccurrences>",
        starts
            .iter()
            .map(|s| format!(
                "<t:DeletedOccurrence><t:Start>{}</t:Start></t:DeletedOccurrence>",
                format_ews_datetime(s)
            ))
            .collect::<String>()
    )
}

fn ews_response_objects_xml(item: &crate::calendar::CalendarItem) -> String {
    let is_meeting = !item.attendees.is_empty();
    let is_organizer = item
        .organizer_email
        .as_deref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let response_requested = item.response_requested.unwrap_or(is_meeting);
    if !is_meeting || is_organizer || !response_requested {
        return String::new();
    }
    "<t:ResponseObjects><t:AcceptItem /><t:TentativelyAcceptItem /><t:DeclineItem /></t:ResponseObjects>".to_string()
}

fn ews_modified_occurrences_xml(
    item_id: &str,
    change_key: &str,
    item: &crate::calendar::CalendarItem,
) -> String {
    let modified = item.exceptions.iter().filter(|e| !e.deleted).map(|e| {
        let start = e.start.unwrap_or(e.exception_start);
        let end = e.end.unwrap_or_else(|| start + chrono::Duration::minutes(30));
        let subject = e.subject.as_deref().unwrap_or(&item.subject);
        format!(
            r#"<t:Occurrence><t:ItemId Id="{}-{}" ChangeKey="{}" /><t:Start>{}</t:Start><t:End>{}</t:End><t:OriginalStart>{}</t:OriginalStart><t:Subject>{}</t:Subject></t:Occurrence>"#,
            xml_escape(item_id), start.timestamp(), xml_escape(change_key),
            format_ews_datetime(&start), format_ews_datetime(&end), format_ews_datetime(&e.exception_start), xml_escape(subject)
        )
    }).collect::<String>();
    if modified.is_empty() {
        String::new()
    } else {
        format!(
            "<t:ModifiedOccurrences>{}</t:ModifiedOccurrences>",
            modified
        )
    }
}

fn ews_month_name(month: &str) -> &'static str {
    match month {
        "1" => "January",
        "2" => "February",
        "3" => "March",
        "4" => "April",
        "5" => "May",
        "6" => "June",
        "7" => "July",
        "8" => "August",
        "9" => "September",
        "10" => "October",
        "11" => "November",
        "12" => "December",
        _ => "January",
    }
}

fn ews_days_of_week(byday: &str) -> String {
    byday
        .replace("MO", "Monday")
        .replace("TU", "Tuesday")
        .replace("WE", "Wednesday")
        .replace("TH", "Thursday")
        .replace("FR", "Friday")
        .replace("SA", "Saturday")
        .replace("SU", "Sunday")
        .replace(',', " ")
}

fn ews_day_of_week_index(ord: i32) -> &'static str {
    match ord {
        1 => "First",
        2 => "Second",
        3 => "Third",
        4 => "Fourth",
        -1 => "Last",
        _ => "First",
    }
}

fn parse_rrule_byday(value: &str) -> Option<(i32, String)> {
    let mut ordinal_end = 0usize;
    for (idx, ch) in value.char_indices() {
        if ch == '-' || ch.is_ascii_digit() {
            ordinal_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let ordinal = if ordinal_end == 0 {
        0
    } else {
        value[..ordinal_end].parse::<i32>().ok()?
    };
    let code = value[ordinal_end..].to_string();
    if code.is_empty() {
        return None;
    }
    Some((ordinal, code))
}

pub(crate) fn render_ews_recurrence_xml(
    rrule: &str,
    start: chrono::DateTime<chrono::Utc>,
) -> String {
    let mut freq = "";
    let mut interval = "1".to_string();
    let mut byday = None;
    let mut bymonthday = None;
    let mut count = None;
    let mut until = None;
    let mut bymonth = None;
    for part in rrule.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            match k {
                "FREQ" => freq = v,
                "INTERVAL" => interval = v.to_string(),
                "BYDAY" => byday = Some(v.to_string()),
                "BYMONTHDAY" => bymonthday = Some(v.to_string()),
                "COUNT" => count = Some(v.to_string()),
                "UNTIL" => until = Some(v.to_string()),
                "BYMONTH" => bymonth = Some(v.to_string()),
                _ => {}
            }
        }
    }
    let pattern = match freq {
        "DAILY" => format!(
            "<t:DailyRecurrence><t:Interval>{}</t:Interval></t:DailyRecurrence>",
            interval
        ),
        "WEEKLY" => format!(
            "<t:WeeklyRecurrence><t:Interval>{}</t:Interval><t:DaysOfWeek>{}</t:DaysOfWeek></t:WeeklyRecurrence>",
            interval,
            ews_days_of_week(&byday.unwrap_or_default())
        ),
        "MONTHLY" => {
            if let Some(byday) = byday.as_deref().and_then(parse_rrule_byday) {
                format!(
                    "<t:RelativeMonthlyRecurrence><t:Interval>{}</t:Interval><t:DaysOfWeek>{}</t:DaysOfWeek><t:DayOfWeekIndex>{}</t:DayOfWeekIndex></t:RelativeMonthlyRecurrence>",
                    interval,
                    ews_days_of_week(&byday.1),
                    ews_day_of_week_index(if byday.0 == 0 { 1 } else { byday.0 })
                )
            } else {
                format!(
                    "<t:AbsoluteMonthlyRecurrence><t:Interval>{}</t:Interval><t:DayOfMonth>{}</t:DayOfMonth></t:AbsoluteMonthlyRecurrence>",
                    interval,
                    bymonthday.unwrap_or_else(|| start.day().to_string())
                )
            }
        }
        "YEARLY" => {
            let month = bymonth.unwrap_or_else(|| start.month().to_string());
            if let Some(byday) = byday.as_deref().and_then(parse_rrule_byday) {
                format!(
                    "<t:RelativeYearlyRecurrence><t:DaysOfWeek>{}</t:DaysOfWeek><t:DayOfWeekIndex>{}</t:DayOfWeekIndex><t:Month>{}</t:Month></t:RelativeYearlyRecurrence>",
                    ews_days_of_week(&byday.1),
                    ews_day_of_week_index(if byday.0 == 0 { 1 } else { byday.0 }),
                    ews_month_name(&month)
                )
            } else {
                format!(
                    "<t:AbsoluteYearlyRecurrence><t:Month>{}</t:Month><t:DayOfMonth>{}</t:DayOfMonth></t:AbsoluteYearlyRecurrence>",
                    ews_month_name(&month),
                    bymonthday.unwrap_or_else(|| start.day().to_string())
                )
            }
        }
        _ => return String::new(),
    };
    let range = if let Some(count) = count {
        format!(
            "<t:NumberedRecurrence><t:StartDate>{}</t:StartDate><t:NumberOfOccurrences>{}</t:NumberOfOccurrences></t:NumberedRecurrence>",
            start.format("%Y-%m-%d"),
            count
        )
    } else if let Some(until) = until {
        let end_date = crate::calendar::parse_datetime(&until)
            .map(|v| v.format("%Y-%m-%d").to_string())
            .unwrap_or(until);
        format!(
            "<t:EndDateRecurrence><t:StartDate>{}</t:StartDate><t:EndDate>{}</t:EndDate></t:EndDateRecurrence>",
            start.format("%Y-%m-%d"),
            end_date
        )
    } else {
        format!(
            "<t:NoEndRecurrence><t:StartDate>{}</t:StartDate></t:NoEndRecurrence>",
            start.format("%Y-%m-%d")
        )
    };
    format!("<t:Recurrence>{}{}</t:Recurrence>", pattern, range)
}

fn render_ews_calendar_item_xml_with_shape(
    item_id: &str,
    change_key: &str,
    item: &crate::calendar::CalendarItem,
    shape: ItemShape,
    has_attachments: bool,
    attachment_summaries: Option<&[crate::attachment::EwsAttachmentSummary]>,
) -> String {
    let created = item.dtstamp.unwrap_or_else(chrono::Utc::now);
    let duration = item.end - item.start;
    let duration_minutes = duration.num_minutes().max(0);
    let hours = duration_minutes / 60;
    let minutes = duration_minutes % 60;
    let is_meeting = !item.attendees.is_empty();
    let is_organizer = item
        .organizer_email
        .as_deref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let is_cancelled = item
        .meeting_status
        .map(|s| (s & 0x04) != 0)
        .unwrap_or(false);
    let mut xml = format!(
        r#"<t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:UID>{}</t:UID><t:Start>{}</t:Start><t:End>{}</t:End><t:IsAllDayEvent>{}</t:IsAllDayEvent>"#,
        xml_escape(item_id),
        xml_escape(change_key),
        xml_escape(&item.subject),
        xml_escape(&item.uid),
        format_ews_datetime(&item.start),
        format_ews_datetime(&item.end),
        if item.all_day { "true" } else { "false" }
    );
    if shape == ItemShape::IdOnly {
        xml.push_str("<t:IsDraft>false</t:IsDraft>");
        xml.push_str("<t:EffectiveRights><t:CreateAssociated>false</t:CreateAssociated><t:CreateContents>true</t:CreateContents><t:CreateHierarchy>false</t:CreateHierarchy><t:Delete>true</t:Delete><t:Modify>true</t:Modify><t:Read>true</t:Read></t:EffectiveRights>");
        xml.push_str("</t:CalendarItem>");
        return xml;
    }
    if !item.location.is_empty() {
        let _ = write!(
            xml,
            "<t:Location>{}</t:Location>",
            xml_escape(&item.location)
        );
    }
    if !item.description.is_empty() {
        let _ = write!(
            xml,
            r#"<t:Body BodyType="Text">{}</t:Body>"#,
            xml_escape(&item.description)
        );
        let _ = write!(
            xml,
            "<t:TextBody>{}</t:TextBody>",
            xml_escape(&item.description)
        );
    }
    if let Some(v) = item.reminder {
        let _ = write!(
            xml,
            "<t:ReminderMinutesBeforeStart>{}</t:ReminderMinutesBeforeStart>",
            v
        );
    }
    let _ = write!(
        xml,
        "<t:ReminderIsSet>{}</t:ReminderIsSet>",
        if item.reminder.is_some() {
            "true"
        } else {
            "false"
        }
    );
    if let Some(v) = item.busy_status {
        let _ = write!(
            xml,
            "<t:LegacyFreeBusyStatus>{}</t:LegacyFreeBusyStatus>",
            busy_status_to_ews(v)
        );
    }
    if let Some(v) = item.sensitivity {
        let _ = write!(
            xml,
            "<t:Sensitivity>{}</t:Sensitivity>",
            sensitivity_to_ews(v)
        );
    }
    if let Some(v) = item.response_requested {
        let _ = write!(
            xml,
            "<t:ResponseRequested>{}</t:ResponseRequested>",
            if v { "true" } else { "false" }
        );
    }
    if let Some(v) = item.disallow_new_time_proposal {
        let _ = write!(
            xml,
            "<t:DisallowNewTimeProposal>{}</t:DisallowNewTimeProposal>",
            if v { "true" } else { "false" }
        );
    }
    if let Some(v) = &item.organizer_email {
        let _ = write!(
            xml,
            r#"<t:Organizer><t:Mailbox><t:Name>{}</t:Name><t:EmailAddress>{}</t:EmailAddress><t:RoutingType>SMTP</t:RoutingType></t:Mailbox></t:Organizer>"#,
            xml_escape(item.organizer_name.as_deref().unwrap_or(v)),
            xml_escape(v)
        );
    }
    let _ = write!(
        xml,
        "<t:DateTimeCreated>{}</t:DateTimeCreated><t:DateTimeReceived>{}</t:DateTimeReceived><t:DateTimeSent>{}</t:DateTimeSent><t:DateTimeStamp>{}</t:DateTimeStamp>",
        format_ews_datetime(&created),
        format_ews_datetime(&created),
        format_ews_datetime(&created),
        format_ews_datetime(&created)
    );
    let _ = write!(xml, "<t:Duration>PT{}H{}M</t:Duration>", hours, minutes);
    let _ = write!(
        xml,
        "<t:CalendarItemType>{}</t:CalendarItemType>",
        ews_calendar_item_type(item)
    );
    let _ = write!(
        xml,
        "<t:MyResponseType>{}</t:MyResponseType>",
        ews_my_response_type(item)
    );
    let _ = write!(
        xml,
        "<t:IsMeeting>{}</t:IsMeeting><t:IsOrganizer>{}</t:IsOrganizer><t:IsRecurring>{}</t:IsRecurring><t:IsCancelled>{}</t:IsCancelled><t:HasAttachments>{}</t:HasAttachments>",
        if is_meeting { "true" } else { "false" },
        if is_organizer { "true" } else { "false" },
        if item.rrule.is_some() {
            "true"
        } else {
            "false"
        },
        if is_cancelled { "true" } else { "false" },
        if has_attachments { "true" } else { "false" }
    );
    if let Some(summaries) = attachment_summaries
        && !summaries.is_empty()
    {
        xml.push_str(&crate::attachment::render_ews_attachments_xml(summaries));
    }
    let _ = write!(
        xml,
        "<t:MeetingRequestWasSent>{}</t:MeetingRequestWasSent>",
        if is_meeting { "true" } else { "false" }
    );
    let _ = write!(
        xml,
        "<t:AllowNewTimeProposal>{}</t:AllowNewTimeProposal>",
        if item.disallow_new_time_proposal.unwrap_or(false) {
            "false"
        } else {
            "true"
        }
    );
    let _ = write!(
        xml,
        "<t:MeetingStatus>{}</t:MeetingStatus>",
        derived_meeting_status(item)
    );
    if let Some(v) = derived_response_type(item) {
        let _ = write!(xml, "<t:ResponseType>{}</t:ResponseType>", v);
    }
    if let Some(v) = item.appointment_reply_time {
        let _ = write!(
            xml,
            "<t:AppointmentReplyTime>{}</t:AppointmentReplyTime>",
            format_ews_datetime(&v)
        );
    }
    if let Some(v) = &item.timezone {
        // Outlook expects a Windows timezone id in StartTimeZone/EndTimeZone (per
        // [MS-OXWSCDATA] t:TimeZoneDefinitionType). Our stored value is IANA, so
        // convert back; fall back to the raw value if unmappable. The Id/Name
        // pair comes from ONE variant lookup so the registry id and the
        // display description always describe the same Windows zone.
        let (win, display) = crate::timezone::iana_to_windows_timezone_pair(v)
            .unwrap_or_else(|| (v.clone(), v.clone()));
        let win_esc = xml_escape(&win);
        // `Name` carries the Windows DISPLAY description ("(UTC-08:00)
        // Pacific Time (US & Canada)") — the same string GetServerTimeZones
        // serves and Exchange itself writes, which Outlook renders in the
        // timezone picker.
        let display_esc = xml_escape(&display);
        // Canonical EWS serialisation: `Id`/`Name` are *attributes* of
        // `TimeZoneDefinitionType` (per the Exchange Web Services schema and the
        // EWS Managed API `WriteAttributesToXml`), emitted as
        // `<t:StartTimeZone Id="..." Name="..."/>` — not the `<t:Id>`/`<t:Name>`
        // child-element shape (Ids are attributes, not elements). Outlook
        // CreateItem/GetItem echo this attribute form, which the inbound
        // `extract_ews_timezone_field_doc` reads back via the `Id` attribute.
        let _ = write!(
            xml,
            "<t:StartTimeZone Id=\"{}\" Name=\"{}\"/>",
            win_esc, display_esc
        );
        let _ = write!(
            xml,
            "<t:EndTimeZone Id=\"{}\" Name=\"{}\"/>",
            win_esc, display_esc
        );
        // <t:MeetingTimeZone> (MS-OXWSCORE §2.2.6, deprecated in favour of
        // StartTimeZone/EndTimeZone but still parsed by Outlook for back-compat)
        // is a `SerializableTimeZone` whose Windows id is the `TimeZoneName`
        // **attribute** — NOT element text. A CalDAV-origin `timezone_blob` is
        // the authoritative multi-line iCalendar VTIMEZONE *block* and would
        // corrupt the EWS envelope if emitted as element text; emit the same
        // Windows id (in its attribute) so it agrees with the standalone
        // <t:StartTimeZone> above.
        let _ = write!(xml, "<t:MeetingTimeZone TimeZoneName=\"{}\"/>", win_esc);
    }
    if let Some(v) = &item.online_meeting_conf_link {
        let _ = write!(
            xml,
            "<t:OnlineMeetingConfLink>{}</t:OnlineMeetingConfLink>",
            xml_escape(v)
        );
    }
    if let Some(v) = &item.online_meeting_external_link {
        let _ = write!(
            xml,
            "<t:OnlineMeetingExternalLink>{}</t:OnlineMeetingExternalLink>",
            xml_escape(v)
        );
    }
    if let Some(v) = &item.client_uid {
        let _ = write!(xml, "<t:ClientUid>{}</t:ClientUid>", xml_escape(v));
    }
    xml.push_str("<t:AdjacentMeetingCount>0</t:AdjacentMeetingCount><t:ConflictingMeetingCount>0</t:ConflictingMeetingCount>");
    if shape == ItemShape::Default {
        xml.push_str(&ews_response_objects_xml(item));
        xml.push_str("<t:IsDraft>false</t:IsDraft>");
        xml.push_str("<t:DisplayTo>");
        xml.push_str(&xml_escape(
            &item
                .attendees
                .iter()
                .map(|a| a.name.as_deref().unwrap_or(&a.email))
                .collect::<Vec<_>>()
                .join("; "),
        ));
        xml.push_str("</t:DisplayTo>");
        let _ = write!(
            xml,
            "<t:LastModifiedName>{}</t:LastModifiedName>",
            xml_escape(item.organizer_name.as_deref().unwrap_or("Unknown"))
        );
        let _ = write!(
            xml,
            "<t:LastModifiedTime>{}</t:LastModifiedTime>",
            format_ews_datetime(&item.dtstamp.unwrap_or_else(chrono::Utc::now))
        );
        let _ = write!(
            xml,
            "<t:Size>{}</t:Size>",
            item.subject.len() + item.description.len() + item.location.len() + 512
        );
        xml.push_str("<t:EffectiveRights><t:CreateAssociated>false</t:CreateAssociated><t:CreateContents>true</t:CreateContents><t:CreateHierarchy>false</t:CreateHierarchy><t:Delete>true</t:Delete><t:Modify>true</t:Modify><t:Read>true</t:Read></t:EffectiveRights>");
        xml.push_str("</t:CalendarItem>");
        return xml;
    }
    xml.push_str(&render_ews_categories(item));
    xml.push_str(&render_ews_attendees(item));
    xml.push_str(&ews_deleted_occurrences_xml(item));
    xml.push_str(&ews_modified_occurrences_xml(item_id, change_key, item));
    if let Some(rrule) = &item.rrule {
        xml.push_str(&render_ews_recurrence_xml(rrule, item.start));
    }
    xml.push_str(&ews_response_objects_xml(item));
    xml.push_str("<t:IsDraft>false</t:IsDraft>");
    xml.push_str("<t:DisplayTo>");
    xml.push_str(&xml_escape(
        &item
            .attendees
            .iter()
            .map(|a| a.name.as_deref().unwrap_or(&a.email))
            .collect::<Vec<_>>()
            .join("; "),
    ));
    xml.push_str("</t:DisplayTo>");
    let _ = write!(
        xml,
        "<t:LastModifiedName>{}</t:LastModifiedName>",
        xml_escape(item.organizer_name.as_deref().unwrap_or("Unknown"))
    );
    let _ = write!(
        xml,
        "<t:LastModifiedTime>{}</t:LastModifiedTime>",
        format_ews_datetime(&item.dtstamp.unwrap_or_else(chrono::Utc::now))
    );
    let _ = write!(
        xml,
        "<t:Size>{}</t:Size>",
        item.subject.len() + item.description.len() + item.location.len() + 512
    );
    xml.push_str("<t:EffectiveRights><t:CreateAssociated>false</t:CreateAssociated><t:CreateContents>true</t:CreateContents><t:CreateHierarchy>false</t:CreateHierarchy><t:Delete>true</t:Delete><t:Modify>true</t:Modify><t:Read>true</t:Read></t:EffectiveRights>");
    xml.push_str("</t:CalendarItem>");
    xml
}

fn render_ews_calendar_item_xml(
    item_id: &str,
    change_key: &str,
    item: &crate::calendar::CalendarItem,
) -> String {
    render_ews_calendar_item_xml_with_shape(
        item_id,
        change_key,
        item,
        ItemShape::AllProperties,
        false,
        None,
    )
}

/// Fetch free-busy information via JMAP Calendar (urn:ietf:params:jmap:calendars).
///
/// Uses `CalendarEvent/query` + `CalendarEvent/get` with the `iCalendar` property
/// to obtain ICS data, then renders the merged free-busy string and events XML
/// using the same logic as the CalDAV path.
///
/// Returns `Ok((merged_freebusy, events_xml))` on success, `Err` to fall back to CalDAV.
async fn fetch_freebusy_jmap(
    jmap: &Arc<JmapClient>,
    mailbox: &str,
    password: &str,
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    interval_minutes: i64,
) -> anyhow::Result<(String, String)> {
    let secret_password = SecretString::from(password.to_string());

    // Check if JMAP Calendar is supported
    if !jmap.supports_calendar(mailbox, &secret_password).await {
        return Err(anyhow::anyhow!("JMAP Calendar not supported by server"));
    }

    let account_id = jmap
        .get_calendar_account_id(mailbox, &secret_password)
        .await?;
    // Honor the requested MergedFreeBusyIntervalInMinutes so the returned
    // MergedFreeBusy string has the same slot granularity the caller (and thus
    // the client) expects, matching the CalDAV fallback path exactly.
    let safe_interval = interval_minutes.clamp(5, 1440);

    // Preferred when the backend advertises it: Principal/getAvailability is
    // the JMAP free/busy primitive and avoids the ICS round-trip. A payload
    // with no usable availability falls through to the event-query path.
    if jmap.supports_availability(mailbox, &secret_password).await {
        match jmap
            .get_availability(
                &account_id,
                &start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                &end.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                mailbox,
                &secret_password,
            )
            .await
        {
            Ok(data) => {
                if let Some(rendered) =
                    JmapClient::availability_to_merged_freebusy(&data, start, end, safe_interval)
                {
                    return Ok(rendered);
                }
            }
            Err(e) => {
                tracing::debug!(
                    target: "ews",
                    error = %e,
                    "Principal/getAvailability failed; falling back to event query"
                );
            }
        }
    }
    let slot_count = (((end - start).num_seconds().max(0) + (safe_interval * 60 - 1))
        / (safe_interval * 60)) as usize;
    let mut merged = vec!['0'; slot_count];
    let mut events_xml_out = String::new();

    let result = jmap
        .query_calendar_events(QueryCalendarEventsParams {
            account_id: &account_id,
            calendar_id: None,
            // RFC 3339 extended format required by Stalwart's JMAP
            // CalendarEvent/query filter deserializer (not basic ISO 8601)
            start: &start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            end: &end.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            position: 0,
            limit: 1000,
            username: mailbox,
            password: &secret_password,
        })
        .await?;

    for event in &result.events {
        if let Some(ics) = event.to_ics()
            && let Some(item) = parse_ics_event(&ics)
        {
            let sd = match item.busy_status.unwrap_or(2) {
                0 => '0',
                1 => '1',
                3 => '3',
                _ => '2',
            };
            for (i, slot) in merged.iter_mut().enumerate() {
                let ss = start + chrono::Duration::minutes((i as i64) * safe_interval);
                let se = ss + chrono::Duration::minutes(safe_interval);
                if item.start < se && item.end > ss && sd > *slot {
                    *slot = sd;
                }
            }
            let busy_type = match item.busy_status.unwrap_or(2) {
                0 => "Free",
                1 => "Tentative",
                3 => "OOF",
                _ => "Busy",
            };
            let _ = write!(
                events_xml_out,
                "<t:CalendarEvent><t:StartTime>{}</t:StartTime><t:EndTime>{}</t:EndTime><t:BusyType>{}</t:BusyType>{}</t:CalendarEvent>",
                format_ews_datetime(&item.start),
                format_ews_datetime(&item.end),
                busy_type,
                ews_calendar_event_details_xml(&item)
            );
        }
    }

    Ok((merged.into_iter().collect(), events_xml_out))
}

async fn merged_freebusy_for_mailbox(
    state: &Arc<AppState>,
    mailbox: &str,
    password: &str,
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    interval_minutes: i64,
) -> (String, String) {
    let safe_interval = interval_minutes.clamp(5, 1440);
    let slot_count = (((end - start).num_seconds().max(0) + (safe_interval * 60 - 1))
        / (safe_interval * 60)) as usize;
    let mut merged = vec!['0'; slot_count];
    let mut events_xml_out = String::new();

    // Try JMAP Calendar first (urn:ietf:params:jmap:calendars).
    // JMAP eliminates ETag complexity and uses a single HTTP endpoint.
    // Falls back to CalDAV if JMAP Calendar is unavailable or fails.
    if let Some(jmap) = &state.jmap_client {
        if let Ok(jmap_result) =
            fetch_freebusy_jmap(jmap, mailbox, password, start, end, interval_minutes).await
        {
            return jmap_result;
        }
        tracing::debug!(target: "ews", "JMAP Calendar free-busy failed, falling back to CalDAV");
    }

    let caldav = match state.caldav() {
        Ok(c) => c,
        Err(_) => {
            merged.fill('4');
            return (merged.into_iter().collect(), events_xml_out);
        }
    };
    if let Ok(calendars) = caldav.find_user_calendars(mailbox, password).await
        && let Some(collection_href) = calendars.first()
        && let Ok(raw_events_xml) = caldav
            .query_events(
                collection_href,
                &start.format("%Y%m%dT%H%M%SZ").to_string(),
                &end.format("%Y%m%dT%H%M%SZ").to_string(),
                mailbox,
                password,
            )
            .await
    {
        let mut reader = Reader::from_str(&raw_events_xml);
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        let mut in_calendar_data = false;
        let mut caldata_buf = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                    in_calendar_data = true;
                    caldata_buf.clear();
                }
                Ok(Event::Text(ref t)) if in_calendar_data => {
                    caldata_buf.push_str(t);
                }
                Ok(Event::CData(ref t)) if in_calendar_data => {
                    caldata_buf.push_str(t.as_ref());
                }
                Ok(Event::GeneralRef(ref r)) if in_calendar_data => {
                    caldata_buf.push_str(&resolve_xml_reference(r.as_ref()));
                }
                Ok(Event::End(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                    in_calendar_data = false;
                    let ics = caldata_buf.trim();
                    // Skip empty calendar-data (likely calendar collection root)
                    if !ics.is_empty()
                        && let Some(item) = parse_ics_event(ics)
                    {
                        let sd = match item.busy_status.unwrap_or(2) {
                            0 => '0',
                            1 => '1',
                            3 => '3',
                            _ => '2',
                        };
                        for (i, slot) in merged.iter_mut().enumerate() {
                            let ss = start + chrono::Duration::minutes((i as i64) * safe_interval);
                            let se = ss + chrono::Duration::minutes(safe_interval);
                            if item.start < se && item.end > ss && sd > *slot {
                                *slot = sd;
                            }
                        }
                        let busy_type = match item.busy_status.unwrap_or(2) {
                            0 => "Free",
                            1 => "Tentative",
                            3 => "OOF",
                            _ => "Busy",
                        };
                        let _ = write!(
                            events_xml_out,
                            "<t:CalendarEvent><t:StartTime>{}</t:StartTime><t:EndTime>{}</t:EndTime><t:BusyType>{}</t:BusyType>{}</t:CalendarEvent>",
                            format_ews_datetime(&item.start),
                            format_ews_datetime(&item.end),
                            busy_type,
                            ews_calendar_event_details_xml(&item)
                        );
                    }
                }
                Ok(Event::Eof) => break,
                _ => {}
            }
            buf.clear();
        }
    } else {
        merged.fill('4');
    }
    (merged.into_iter().collect(), events_xml_out)
}

fn suggestion_day_keys(
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    if end <= start {
        return vec![start.format("%Y-%m-%d").to_string()];
    }
    let mut day = start.date_naive();
    let last = (end - chrono::Duration::seconds(1)).date_naive();
    let mut days = Vec::new();
    while day <= last {
        days.push(day.format("%Y-%m-%d").to_string());
        let Some(next_day) = day.succ_opt() else {
            break;
        };
        day = next_day;
    }
    days
}

fn suggestions_xml_for_window(
    merged: &str,
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    slot_minutes: i64,
    meeting_minutes: i64,
) -> String {
    let safe_slot = slot_minutes.clamp(5, 1440);
    let safe_meeting = meeting_minutes.clamp(safe_slot, 24 * 60);
    let slots_needed = ((safe_meeting + safe_slot - 1) / safe_slot) as usize;
    let mut day_buckets: std::collections::BTreeMap<String, Vec<String>> =
        suggestion_day_keys(start, end)
            .into_iter()
            .map(|day| (day, Vec::new()))
            .collect();
    let chars = merged.chars().collect::<Vec<_>>();
    for idx in 0..chars.len() {
        if chars[idx] != '0' {
            continue;
        }
        if idx + slots_needed > chars.len()
            || chars[idx..idx + slots_needed].iter().any(|c| *c != '0')
        {
            continue;
        }
        let slot_start = start + chrono::Duration::minutes((idx as i64) * safe_slot);
        let slot_end = slot_start + chrono::Duration::minutes(safe_meeting);
        if slot_end > end {
            continue;
        }
        let day_key = slot_start.format("%Y-%m-%d").to_string();
        let entry = day_buckets.entry(day_key).or_default();
        if entry.len() >= 8 {
            continue;
        }
        entry.push(format!("<t:Suggestion><t:MeetingTime>{}</t:MeetingTime><t:IsWorkTime>true</t:IsWorkTime><t:SuggestionQuality>Excellent</t:SuggestionQuality></t:Suggestion>", format_ews_datetime(&slot_start)));
    }
    let day_results = day_buckets.into_iter().map(|(day, suggestions)| {
        let quality = if suggestions.is_empty() { "Poor" } else { "Excellent" };
        format!("<t:SuggestionDayResult><t:Date>{}</t:Date><t:DayQuality>{}</t:DayQuality><t:SuggestionArray>{}</t:SuggestionArray></t:SuggestionDayResult>",
            day, quality, suggestions.join(""))
    }).collect::<String>();
    format!(
        r#"<m:SuggestionsResponse>
  <m:ResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:ResponseMessage>
  <m:SuggestionDayResultArray>{}</m:SuggestionDayResultArray>
</m:SuggestionsResponse>"#,
        day_results
    )
}

fn merge_merged_freebusy(a: &str, b: &str) -> String {
    a.bytes()
        .zip_longest(b.bytes())
        .map(|pair| {
            let (l, r) = pair.or(b'0', b'0');
            char::from(l.max(r))
        })
        .collect()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            ("WWW-Authenticate", "Basic realm=\"EWS\""),
            (
                "Strict-Transport-Security",
                "max-age=63072000; includeSubDomains",
            ),
        ],
        "Unauthorized",
    )
        .into_response()
}

pub(crate) fn soap_ok(inner: String) -> Response {
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>
    {svi}
  </s:Header>
  <s:Body>{inner}</s:Body>
</s:Envelope>"#,
        svi = version::current().render_ews_header(EWS_TYPE_NS),
        inner = inner
    );
    ews_response(StatusCode::OK, xml)
}

/// SOAP 1.1 fault for a non-success EWS response.
///
/// The `<faultcode>` is derived from the HTTP status: `s:Server` for a 5xx
/// (the request was well-formed but the gateway/backend failed) and `s:Client`
/// otherwise (the request itself was wrong). SOAP 1.1 reserves `s:Client` for
/// request-caused faults, and some stacks treat `s:Client` faults as
/// permanent/non-retryable, so a transient outage must not be reported as one.
fn soap_fault(code: &str, message: &str, status: StatusCode) -> Response {
    let fault_code = if status.is_server_error() {
        "s:Server"
    } else {
        "s:Client"
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>{svi}</s:Header>
  <s:Body><s:Fault><faultcode>{fault_code}</faultcode><faultstring>{}</faultstring><detail><m:ResponseCode xmlns:m="{}">{}</m:ResponseCode></detail></s:Fault></s:Body>
</s:Envelope>"#,
        xml_escape(message),
        EWS_MSG_NS,
        xml_escape(code),
        svi = version::current().render_ews_header(EWS_TYPE_NS)
    );
    ews_response(status, xml)
}

/// 503 SOAP fault returned when the authentication backend is unreachable
/// (AUDIT.md §17/§18).
///
/// EWS clients retry a transient server error; they treat 401 as a bad
/// password and prompt the user. `ErrorServerBusy` is the closest EWS code for
/// "try again shortly" ([MS-OXWSCDATA] §2.2.1.1) and, unlike a plain success
/// envelope, is unambiguously an error. The 503 makes [`soap_fault`] emit an
/// `s:Server` faultcode, so the failure reads as server-side and retryable.
///
/// A `Retry-After` header bounds the client's backoff, mirroring the EAS 503
/// path (`AUTH_BACKEND_RETRY_AFTER_SECS` in `eas.rs`). Without it a client may
/// retry immediately and re-probe a down backend on every request.
fn ews_backend_unavailable() -> Response {
    let mut resp = soap_fault(
        "ErrorServerBusy",
        "Authentication backend temporarily unavailable; retry shortly",
        StatusCode::SERVICE_UNAVAILABLE,
    );
    resp.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_str(&crate::eas::AUTH_BACKEND_RETRY_AFTER_SECS.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("12")),
    );
    resp
}

fn validate_requested_folder(
    action: &EwsAction,
    owner: &str,
    body: &str,
) -> Result<(), Box<Response>> {
    let distinguished = extract_first_attr(body, b"DistinguishedFolderId", b"Id");
    let explicit_id = extract_first_attr(body, b"FolderId", b"Id");
    let parent_id = extract_first_attr(body, b"ParentFolderId", b"Id");
    let sync_id = extract_first_attr(body, b"SyncFolderId", b"Id");

    let all_owner_ids: Vec<String> = [
        DistinguishedFolder::Calendar,
        DistinguishedFolder::MsgFolderRoot,
        DistinguishedFolder::Inbox,
        DistinguishedFolder::SentItems,
        DistinguishedFolder::DeletedItems,
        DistinguishedFolder::Drafts,
        DistinguishedFolder::Outbox,
        DistinguishedFolder::JunkEmail,
        DistinguishedFolder::Contacts,
        DistinguishedFolder::Tasks,
        DistinguishedFolder::Notes,
        DistinguishedFolder::Journal,
    ]
    .iter()
    .map(|&f| folder_id_for(owner, f))
    .collect();

    for maybe_id in [&explicit_id, &parent_id, &sync_id] {
        if let Some(fid) = maybe_id
            && fid != "root"
            && !all_owner_ids.contains(fid)
        {
            return Err(operation_error_response(
                action,
                "ErrorFolderNotFound",
                "Requested folder was not found for this mailbox",
                StatusCode::OK,
            )
            .into());
        }
    }

    if let Some(error_code) = validate_folder_request(
        owner,
        distinguished.as_deref(),
        explicit_id.as_deref(),
        sync_id.as_deref(),
    ) {
        return Err(operation_error_response(
            action,
            error_code,
            "Requested folder was not found for this mailbox",
            StatusCode::OK,
        )
        .into());
    }
    Ok(())
}

struct CurrentCalendarItem {
    row: EwsItemRow,
    item: crate::calendar::CalendarItem,
}

fn parse_calendar_view_window(
    body: &str,
) -> Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    let start = extract_first_attr(body, b"CalendarView", b"StartDate")
        .and_then(|v| crate::calendar::parse_datetime(&v));
    let end = extract_first_attr(body, b"CalendarView", b"EndDate")
        .and_then(|v| crate::calendar::parse_datetime(&v));
    match (start, end) {
        (Some(s), Some(e)) if e > s => Some((s, e)),
        _ => None,
    }
}

fn requested_freebusy_view_type(body: &str) -> &'static str {
    match extract_first_tag_text(body, b"RequestedView")
        .unwrap_or_else(|| "MergedOnly".to_string())
        .to_ascii_lowercase()
        .as_str()
    {
        "freebusy" => "FreeBusy",
        "freebusydetailed" => "Detailed",
        "detailedmerged" => "DetailedMerged",
        _ => "MergedOnly",
    }
}

fn requested_item_shape(body: &str) -> ItemShape {
    match extract_first_tag_text(body, b"BaseShape")
        .unwrap_or_else(|| "AllProperties".to_string())
        .to_ascii_lowercase()
        .as_str()
    {
        "idonly" => ItemShape::IdOnly,
        "default" => ItemShape::Default,
        _ => ItemShape::AllProperties,
    }
}

/// Whether the request names the contact photo EXPLICITLY through
/// `<t:AdditionalProperties><t:FieldURI FieldURI="contacts:Photo"/>`, which
/// [MS-OXWSXPROP] allows in ADDITION to any base shape: a `BaseShape=IdOnly`
/// or `Default` GetItem can still ask for the photo, and answering without it
/// makes the client show a blank avatar.
fn requested_contact_photo(body: &str) -> bool {
    requested_field_uri(body, "contacts:Photo")
}

/// Whether the request names `field` explicitly through a `<t:FieldURI
/// FieldURI="…"/>` (any namespace prefix, entities decoded, comments
/// ignored). [MS-OXWSXPROP] allows AdditionalProperties in ADDITION to a base
/// shape, so `BaseShape=IdOnly` can still select one specific field.
fn requested_field_uri(body: &str, field: &str) -> bool {
    // A substring test is wrong in BOTH directions: a comment that mentions
    // the field name would leak data the client never asked for, and the
    // entity-encoded attribute value `contacts:Ph&#111;to` names the same
    // property but would not match. Parse the `FieldURI` ATTRIBUTE instead;
    // the XML reader decodes entities and never reports comment content.
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.name().local_name().as_ref() == "FieldURI" {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == "FieldURI"
                            && let Ok(value) = attr.normalized_value(XmlVersion::Implicit1_0)
                            && value.trim().eq_ignore_ascii_case(field)
                        {
                            return true;
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
}

async fn load_current_calendar_items(
    state: &Arc<AppState>,
    owner: &str,
    password: &str,
    window: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
) -> Result<Vec<CurrentCalendarItem>, anyhow::Error> {
    // Preferred backend is JMAP Calendar when the `prefer_jmap_calendar` flag
    // is set AND Stalwart advertises the `urn:ietf:params:jmap:calendars`
    // capability. CalDAV remains the fallback behind capability detection.
    if state.cfg.prefer_jmap_calendar
        && let Some(jmap) = &state.jmap_client
    {
        let password_secret = SecretString::from(password);
        if !jmap.supports_calendar(owner, &password_secret).await {
            tracing::debug!(target: "ews", "JMAP Calendar capability not advertised by server, falling back to CalDAV");
            return load_current_calendar_items_caldav(state, owner, password, window).await;
        }
        // Get calendar account ID
        let account_id = match jmap.get_calendar_account_id(owner, &password_secret).await {
            Ok(id) => id,
            Err(e) => {
                tracing::debug!(target: "ews", error = %e, "JMAP get_calendar_account_id failed, falling back to CalDAV");
                return load_current_calendar_items_caldav(state, owner, password, window).await;
            }
        };
        // Determine time window
        let (start, end) = window.unwrap_or_else(|| {
            (
                chrono::Utc::now() - chrono::Duration::weeks(104),
                chrono::Utc::now() + chrono::Duration::weeks(104),
            )
        });
        // Query events. A failure here means the advertised JMAP Calendar
        // capability is not actually usable (e.g. the endpoint returned an
        // error); fall back to CalDAV rather than surfacing an EWS 500.
        let query_params = QueryCalendarEventsParams {
            account_id: &account_id,
            calendar_id: None,
            start: &start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            end: &end.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            position: 0,
            limit: 10000, // large enough to capture all events in window
            username: owner,
            password: &password_secret,
        };
        let query_result = match jmap.query_calendar_events(query_params).await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(target: "ews", error = %e, "JMAP query_calendar_events failed, falling back to CalDAV");
                return load_current_calendar_items_caldav(state, owner, password, window).await;
            }
        };
        // Filter out events without IDs; collect as Vec<String>
        let event_ids: Vec<String> = query_result
            .events
            .iter()
            .filter_map(|e| e.id.clone())
            .collect();
        if event_ids.is_empty() {
            return Ok(vec![]);
        }
        // Batch fetch events. As above, fall back to CalDAV on failure so a
        // healthy CalDAV backend is still serviced.
        let event_map = match jmap
            .get_calendar_events(&account_id, &event_ids, None, owner, &password_secret)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(target: "ews", error = %e, "JMAP get_calendar_events failed, falling back to CalDAV");
                return load_current_calendar_items_caldav(state, owner, password, window).await;
            }
        };
        // Build output
        let mut out = Vec::new();
        for event_id in &event_ids {
            if let Some((ics, etag)) = event_map.get(event_id)
                && let Some(ci) = parse_ics_event(ics)
            {
                // Clone values we need before moving ci
                let ci_uid = ci.uid.clone();
                // Reuse an existing server_id when this event was previously
                // mapped under CalDAV (same iCal UID), so flipping the default
                // backend does not present the event to clients under a new
                // Exchange ID. Otherwise derive a stable JMAP-backed ID.
                let server_id = if ci_uid.is_empty() {
                    None
                } else {
                    state
                        .storage
                        .get_ews_item_by_uid(owner, &ci_uid)
                        .await
                        .ok()
                        .flatten()
                        .map(|row| row.server_id)
                }
                .unwrap_or_else(|| {
                    generate_server_id(
                        state.cfg.hmac_secret(),
                        &format!("jmap:{}:{}", owner, event_id),
                    )
                });
                out.push(CurrentCalendarItem {
                    row: EwsItemRow {
                        server_id: server_id.clone(),
                        caldav_href: None,
                        resource_href: format!("jmap://calendar/{}/{}", account_id, event_id),
                        uid: Some(ci_uid.clone()),
                        etag: Some(etag.clone()),
                        updated_at: None,
                    },
                    item: ci,
                });
                // Upsert into storage for future lookups
                if let Err(e) = state
                    .storage
                    .upsert_item_map(
                        owner,
                        "", // caldav_href empty for JMAP
                        &format!("jmap://calendar/{}/{}", account_id, event_id),
                        &server_id,
                        &ci_uid,
                        etag,
                    )
                    .await
                {
                    tracing::warn!(server_id = %server_id, error = %e, "Failed to upsert item map in load_current_calendar_items (JMAP)");
                }
            }
        }
        return Ok(out);
    }
    // Fallback to CalDAV implementation
    load_current_calendar_items_caldav(state, owner, password, window).await
}

async fn load_current_calendar_items_caldav(
    state: &Arc<AppState>,
    owner: &str,
    password: &str,
    window: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
) -> Result<Vec<CurrentCalendarItem>, anyhow::Error> {
    let caldav = state
        .caldav()
        .map_err(|e| anyhow!("CalDAV client unavailable: {e}"))?;
    let calendars = caldav.find_user_calendars(owner, password).await?;
    let collection_href = calendars
        .first()
        .ok_or_else(|| anyhow::anyhow!("no calendars found"))?
        .clone();
    let (start, end) = window.unwrap_or_else(|| {
        (
            chrono::Utc::now() - chrono::Duration::weeks(104),
            chrono::Utc::now() + chrono::Duration::weeks(104),
        )
    });
    let events_xml = caldav
        .query_events(
            &collection_href,
            &start.format("%Y%m%dT%H%M%SZ").to_string(),
            &end.format("%Y%m%dT%H%M%SZ").to_string(),
            owner,
            password,
        )
        .await?;
    let mut reader = Reader::from_str(&events_xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_caldata = false;
    let mut in_href = false;
    let mut in_getetag = false;
    let mut caldata_buf = String::new();
    let mut href = String::new();
    let mut etag = String::new();
    let mut ics = String::new();
    let mut out = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e.name().local_name().as_ref() {
                "href" => {
                    in_href = true;
                    href.clear();
                }
                "getetag" => {
                    in_getetag = true;
                    etag.clear();
                }
                "calendar-data" => {
                    in_caldata = true;
                    caldata_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Text(ref t)) if in_href => {
                href.push_str(t.as_ref());
            }
            Ok(Event::GeneralRef(ref r)) if in_href => {
                href.push_str(&resolve_xml_reference(r.as_ref()));
            }
            Ok(Event::Text(ref t)) if in_getetag => {
                etag.push_str(t.as_ref());
            }
            Ok(Event::GeneralRef(ref r)) if in_getetag => {
                etag.push_str(&resolve_xml_reference(r.as_ref()));
            }
            Ok(Event::Text(ref t)) if in_caldata => {
                caldata_buf.push_str(t);
            }
            Ok(Event::CData(ref t)) if in_caldata => {
                caldata_buf.push_str(t.as_ref());
            }
            Ok(Event::GeneralRef(ref r)) if in_caldata => {
                caldata_buf.push_str(&resolve_xml_reference(r.as_ref()));
            }
            Ok(Event::End(ref e)) => match e.name().local_name().as_ref() {
                "href" => {
                    in_href = false;
                    href = href.trim().to_string();
                }
                "getetag" => {
                    in_getetag = false;
                    etag = etag.trim().trim_matches('"').to_string();
                }
                "calendar-data" if in_caldata => {
                    in_caldata = false;
                    ics = caldata_buf.trim().to_string();
                }
                "response" => {
                    if !href.is_empty()
                        && let Some(item) = parse_ics_event(&ics)
                    {
                        let server_id = generate_server_id(state.cfg.hmac_secret(), &href);
                        let safe_etag = if etag.is_empty() {
                            caldav
                                .get_etag(&href, owner, password)
                                .await
                                .ok()
                                .flatten()
                                .unwrap_or_else(|| {
                                    format!(
                                        "{}{}",
                                        crate::caldav::CaldavClient::SYNTHETIC_ETAG_PREFIX,
                                        const_hex::encode({
                                            let mut h = Sha256::new();
                                            h.update(server_id.as_bytes());
                                            h.finalize()
                                        })
                                    )
                                })
                        } else {
                            etag.clone()
                        };
                        if let Err(e) = state
                            .storage
                            .upsert_item_map(
                                owner,
                                &collection_href,
                                &href,
                                &server_id,
                                &item.uid,
                                &safe_etag,
                            )
                            .await
                        {
                            tracing::warn!(server_id = %server_id, error = %e, "Failed to upsert item map in load_current_calendar_items");
                        }
                        out.push(CurrentCalendarItem {
                            row: EwsItemRow {
                                server_id,
                                resource_href: href.clone(),
                                uid: Some(item.uid.clone()),
                                caldav_href: Some(collection_href.clone()),
                                etag: Some(safe_etag),
                                updated_at: None,
                            },
                            item,
                        });
                    }
                    href.clear();
                    etag.clear();
                    ics.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

fn requested_folder_from_ids(body: &str, owner: &str) -> DistinguishedFolder {
    requested_folder_from_ids_with_order(
        body,
        owner,
        &[b"FolderId".as_slice(), b"ParentFolderId".as_slice()],
    )
}

fn requested_find_folder_parent_from_ids(body: &str, owner: &str) -> DistinguishedFolder {
    if let Some(folder_ref) = extract_find_folder_parent_id(body) {
        return resolve_requested_folder_ref(folder_ref, owner);
    }

    DistinguishedFolder::Calendar
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RequestedFolderRef {
    Distinguished(String),
    Explicit(String),
}

fn extract_find_folder_parent_id(body: &str) -> Option<RequestedFolderRef> {
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_parent_folder_ids = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "ParentFolderIds" => {
                in_parent_folder_ids = true;
            }
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if in_parent_folder_ids
                    && matches!(
                        e.name().local_name().as_ref(),
                        "FolderId" | "DistinguishedFolderId"
                    ) =>
            {
                for a in e.attributes().flatten() {
                    if a.key.local_name().as_ref() == "Id"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        let id = v.into_owned();
                        return Some(
                            if e.name().local_name().as_ref() == "DistinguishedFolderId" {
                                RequestedFolderRef::Distinguished(id)
                            } else {
                                RequestedFolderRef::Explicit(id)
                            },
                        );
                    }
                }
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "ParentFolderIds" => {
                in_parent_folder_ids = false;
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

fn requested_folder_from_ids_with_order(
    body: &str,
    owner: &str,
    folder_tags: &[&[u8]],
) -> DistinguishedFolder {
    if let Some(distinguished_id) = extract_first_attr(body, b"DistinguishedFolderId", b"Id") {
        return parse_distinguished_folder_id(&distinguished_id)
            .unwrap_or(DistinguishedFolder::Calendar);
    }

    // Also try resolving by explicit folder IDs — clients like eM Client may query by
    // ID after receiving it from SyncFolderHierarchy or FindFolder. EWS also accepts
    // the literal root ID, which maps to MsgFolderRoot.
    for tag in folder_tags {
        if let Some(id) = extract_first_attr(body, tag, b"Id") {
            return resolve_explicit_folder_id(&id, owner);
        }
    }

    DistinguishedFolder::Calendar
}

fn resolve_requested_folder_ref(
    folder_ref: RequestedFolderRef,
    owner: &str,
) -> DistinguishedFolder {
    match folder_ref {
        RequestedFolderRef::Distinguished(id) => {
            parse_distinguished_folder_id(&id).unwrap_or(DistinguishedFolder::Calendar)
        }
        RequestedFolderRef::Explicit(id) => resolve_explicit_folder_id(&id, owner),
    }
}

fn parse_distinguished_folder_id(id: &str) -> Result<DistinguishedFolder, String> {
    let normalized = id.trim();
    DistinguishedFolder::from_str(normalized)
        .map_err(|()| format!("unrecognized distinguished folder id: {normalized:?}"))
}

fn resolve_explicit_folder_id(id: &str, owner: &str) -> DistinguishedFolder {
    if id.eq_ignore_ascii_case("root") {
        return DistinguishedFolder::MsgFolderRoot;
    }

    resolve_folder_id(id, owner).unwrap_or(DistinguishedFolder::Calendar)
}

async fn handle_get_folder(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let owner = owner_from_username(&auth.username);
    // An explicit FolderId that is not a distinguished folder is a user-created
    // (JMAP) mailbox id — the same id `SyncFolderHierarchy` and `FindFolder`
    // hand the client. Resolving it before validation is what makes `GetFolder`
    // work for a folder the client itself created; an id that matches neither is
    // rejected by `validate_requested_folder` below.
    if let Some(id) = extract_first_attr(body, b"FolderId", b"Id")
        && extract_first_attr(body, b"DistinguishedFolderId", b"Id").is_none()
        && resolve_folder_id(&id, owner).is_none()
        && id != "root"
    {
        return get_folder_custom(state, auth, &id).await;
    }
    if let Err(resp) = validate_requested_folder(&EwsAction::GetFolder, owner, body) {
        return *resp;
    }
    let folder = requested_folder_from_ids(body, owner);
    let total_count =
        if folder.is_calendar() || matches!(folder, DistinguishedFolder::MsgFolderRoot) {
            load_current_calendar_items(state, owner, auth.password.expose_secret(), None)
                .await
                .map(|v| v.len())
                .unwrap_or(0)
        } else {
            0
        };
    let folders_xml = render_folder_xml(owner, folder, total_count);
    let response = format!(
        r#"<m:GetFolderResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetFolderResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Folders>{}</m:Folders></m:GetFolderResponseMessage></m:ResponseMessages></m:GetFolderResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, folders_xml
    );
    soap_ok(response)
}

async fn handle_find_folder(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let owner = owner_from_username(&auth.username);
    // An explicit FolderId that doesn't match any distinguished folder is an
    // EWS/JMAP custom folder id (created via CreateFolder). FindFolder against
    // it lists that mailbox's custom children instead of erroring.
    let custom_parent_id: Option<String> = {
        let explicit = extract_first_attr(body, b"FolderId", b"Id");
        let distinguished = extract_first_attr(body, b"DistinguishedFolderId", b"Id");
        match (&explicit, &distinguished) {
            (Some(id), None) if resolve_folder_id(id, owner).is_none() => {
                let req = format!("<t:FolderId Id=\"{}\"/>", id);
                if body.contains(&req) || body.contains(&format!("\"{}\"", id)) {
                    Some(id.clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    if custom_parent_id.is_none()
        && let Err(resp) = validate_requested_folder(&EwsAction::FindFolder, owner, body)
    {
        return *resp;
    }
    if let Some(parent_id) = custom_parent_id {
        return find_folder_custom_children(state, auth, &parent_id).await;
    }
    let parent_folder = requested_find_folder_parent_from_ids(body, owner);
    let (total_count, folders_xml) = if matches!(parent_folder, DistinguishedFolder::MsgFolderRoot)
    {
        let count = load_current_calendar_items(state, owner, auth.password.expose_secret(), None)
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        // Return MsgFolderRoot's direct children so clients have folder IDs for
        // operations like GetUserConfiguration.
        let (n0, mut xml) = render_root_and_children(owner, count);
        // Append custom JMAP mailboxes (user-created folders) as direct
        // children with their JMAP ids, mirroring what MAPI's content table
        // and the EWS CreateFolder response expose.
        let mut extra = 0usize;
        if let Some(jmap) = state.jmap_client.as_ref()
            && let Ok(mailboxes) = jmap.query_mailboxes(&auth.username, &auth.password).await
        {
            let root_parent_id = folder_id_for(owner, DistinguishedFolder::MsgFolderRoot);
            for m in &mailboxes.mailboxes {
                // Role-based mailboxes are already rendered by
                // render_root_and_children under their distinguished names.
                if m.role.is_some() {
                    continue;
                }
                if m.parent_id.is_some() {
                    // Nested folders are surfaced via FindFolder/CreateFolder
                    // ids; only root-level customs are rendered here.
                    continue;
                }
                let Some(id) = m.id.as_deref() else { continue };
                let name = m.name.clone().unwrap_or_else(|| "Folder".to_string());
                let child_count = mailboxes
                    .mailboxes
                    .iter()
                    .filter(|c| c.parent_id.as_deref() == Some(id))
                    .count();
                let _ = write!(
                    xml,
                    "<t:Folder><t:FolderId Id=\"{}\" ChangeKey=\"1\"/>\
                         <t:ParentFolderId Id=\"{}\"/>\
                         <t:DisplayName>{}</t:DisplayName>\
                         <t:TotalCount>{}</t:TotalCount>\
                         <t:ChildFolderCount>{}</t:ChildFolderCount>\
                         <t:UnreadCount>{}</t:UnreadCount></t:Folder>",
                    xml_escape(id),
                    xml_escape(&root_parent_id),
                    xml_escape(&name),
                    m.total_emails.unwrap_or(0),
                    child_count,
                    m.unread_emails.unwrap_or(0),
                );
                extra += 1;
            }
        }
        (n0 + extra, xml)
    } else {
        (0usize, String::new())
    };
    let response = format!(
        r#"<m:FindFolderResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindFolderResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView="{}" IncludesLastItemInRange="true"><t:Folders>{}</t:Folders></m:RootFolder></m:FindFolderResponseMessage></m:ResponseMessages></m:FindFolderResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, total_count, folders_xml
    );
    soap_ok(response)
}

/// FindFolder against a custom (JMAP mailbox) parent: render its JMAP
/// children as Folder elements addressed by their JMAP ids.
async fn find_folder_custom_children(
    state: &Arc<AppState>,
    auth: &AuthContext,
    parent_id: &str,
) -> Response {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return operation_error_response(
            &EwsAction::FindFolder,
            "ErrorInternalServerError",
            "JMAP backend not configured",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let mailboxes = match jmap.query_mailboxes(&auth.username, &auth.password).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e, "Mailbox/query failed in FindFolder");
            return operation_error_response(
                &EwsAction::FindFolder,
                "ErrorInternalServerError",
                "Could not list custom folders",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    if !mailboxes
        .mailboxes
        .iter()
        .any(|m| m.id.as_deref() == Some(parent_id))
    {
        return operation_error_response(
            &EwsAction::FindFolder,
            "ErrorFolderNotFound",
            "Requested folder was not found for this mailbox",
            StatusCode::OK,
        );
    }
    let mut xml = String::new();
    let mut total = 0usize;
    for m in mailboxes
        .mailboxes
        .iter()
        .filter(|m| m.parent_id.as_deref() == Some(parent_id))
    {
        let Some(id) = m.id.as_deref() else { continue };
        let name = m.name.clone().unwrap_or_else(|| "Folder".to_string());
        let child_count = mailboxes
            .mailboxes
            .iter()
            .filter(|c| c.parent_id.as_deref() == Some(id))
            .count();
        let _ = write!(
            xml,
            "<t:Folder><t:FolderId Id=\"{}\" ChangeKey=\"1\"/>\
             <t:ParentFolderId Id=\"{}\"/>\
             <t:DisplayName>{}</t:DisplayName>\
             <t:TotalCount>{}</t:TotalCount>\
             <t:ChildFolderCount>{}</t:ChildFolderCount>\
             <t:UnreadCount>{}</t:UnreadCount></t:Folder>",
            xml_escape(id),
            xml_escape(parent_id),
            xml_escape(&name),
            m.total_emails.unwrap_or(0),
            child_count,
            m.unread_emails.unwrap_or(0),
        );
        total += 1;
    }
    let response = format!(
        r#"<m:FindFolderResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindFolderResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView="{}" IncludesLastItemInRange="true"><t:Folders>{}</t:Folders></m:RootFolder></m:FindFolderResponseMessage></m:ResponseMessages></m:FindFolderResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, total, xml
    );
    soap_ok(response)
}

/// GetFolder for one user-created (JMAP) mail folder, addressed by its mailbox
/// id. A folder the authenticated owner does not own is `ErrorFolderNotFound`
/// (the same answer validation would give), and a backend failure is a
/// retryable server error — never "not found", which the client would treat as
/// a vanished folder.
async fn get_folder_custom(state: &Arc<AppState>, auth: &AuthContext, folder_id: &str) -> Response {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return operation_error_response(
            &EwsAction::GetFolder,
            "ErrorInternalServerError",
            "JMAP backend not configured",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let mailboxes = match jmap.query_mailboxes(&auth.username, &auth.password).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(error = %e, "Mailbox/query failed in GetFolder");
            return operation_error_response(
                &EwsAction::GetFolder,
                "ErrorServerBusy",
                "Could not read the folder",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let Some(m) = mailboxes
        .mailboxes
        .iter()
        .find(|m| m.id.as_deref() == Some(folder_id))
    else {
        return operation_error_response(
            &EwsAction::GetFolder,
            "ErrorFolderNotFound",
            "Requested folder was not found for this mailbox",
            StatusCode::OK,
        );
    };
    let parent = m
        .parent_id
        .clone()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| {
            folder_id_for(
                owner_from_username(&auth.username),
                DistinguishedFolder::MsgFolderRoot,
            )
        });
    let child_count = mailboxes
        .mailboxes
        .iter()
        .filter(|c| c.parent_id.as_deref() == Some(folder_id))
        .count();
    let name = m.name.clone().unwrap_or_else(|| "Folder".to_string());
    let folders_xml = format!(
        "<t:Folder><t:FolderId Id=\"{}\" ChangeKey=\"1\"/>\
         <t:ParentFolderId Id=\"{}\" ChangeKey=\"1\"/>\
         <t:DisplayName>{}</t:DisplayName>\
         <t:TotalCount>0</t:TotalCount>\
         <t:ChildFolderCount>{}</t:ChildFolderCount>\
         <t:UnreadCount>{}</t:UnreadCount></t:Folder>",
        xml_escape(folder_id),
        xml_escape(&parent),
        xml_escape(&name),
        child_count,
        m.unread_emails.unwrap_or(0),
    );
    soap_ok(format!(
        r#"<m:GetFolderResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetFolderResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Folders>{}</m:Folders></m:GetFolderResponseMessage></m:ResponseMessages></m:GetFolderResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, folders_xml
    ))
}

/// Handle EWS FindItem for email folders by routing to JMAP.
///
/// Per MS-OXWSCORE §3.1.4.6, FindItem queries items in a folder.
/// For email folders, we translate to JMAP Email/query and Email/get.
async fn handle_find_email_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
    folder: &DistinguishedFolder,
) -> Response {
    let max = extract_int(body, b"MaxEntriesReturned", 50);
    let offset = extract_int(body, b"Offset", 0);
    let include_mime = include_mime_content_requested(body);
    let mailbox_role = match folder {
        DistinguishedFolder::Inbox => "inbox",
        DistinguishedFolder::SentItems => "sentitems",
        DistinguishedFolder::Drafts => "drafts",
        DistinguishedFolder::DeletedItems => "deleteditems",
        DistinguishedFolder::JunkEmail => "junkemail",
        DistinguishedFolder::Outbox => "outbox",
        // MsgFolderRoot is the email root — not a specific mailbox.
        // Returning "inbox" here is a safe fallback since the client
        // is querying the top-level email folder.
        DistinguishedFolder::MsgFolderRoot => "inbox",
        _ => {
            tracing::warn!(
                ?folder,
                "Unrecognised EWS folder for email FindItem; returning empty"
            );
            "outbox" // fetch_emails_jmap returns empty for outbox
        }
    };

    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::FindItem,
                "ErrorInternalServerError",
                "JMAP client not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "Failed to get JMAP account ID for FindItem email");
            return operation_error_response(
                &EwsAction::FindItem,
                "ErrorInternalServerError",
                "Failed to get email account",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Translate the EWS search request (QueryString AQS and/or a structured
    // Restriction) into a JMAP Email/query filter so that "Search Inbox" is
    // functional rather than silently returning the first page of messages.
    // The Restriction takes precedence when both are present, matching the
    // documented EWS behaviour that a structured restriction is more specific
    // than a free-form query string.
    let search = extract_ews_search_filter(body);

    // A search was specified but cannot be faithfully translated: return an
    // empty result set rather than silently listing the whole mailbox.
    if search == crate::ews_search::TranslatedSearch::Unsupported {
        return soap_ok(format!(
            r#"<m:FindItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView="0" IncludesLastItemInRange="true" IndexedPagingOffset="0"><t:Items/></m:RootFolder></m:FindItemResponseMessage></m:ResponseMessages></m:FindItemResponse>"#,
            EWS_MSG_NS, EWS_TYPE_NS
        ));
    }

    let search_filter = match search {
        crate::ews_search::TranslatedSearch::Filter(filter) => Some(filter),
        _ => None,
    };

    match crate::email::fetch_emails_jmap(
        state,
        &crate::email::FetchEmailsParams {
            account_id: &account_id,
            mailbox_role,
            position: offset as u64,
            limit: max as u64,
            username: &auth.username,
            password: &auth.password,
            search_filter,
            mailbox_id: None,
            anchor: None,
            anchor_offset: 0,
        },
    )
    .await
    {
        Ok(result) => {
            let emails = result.emails;
            let total_items = result.total; // JMAP calculateTotal, not page length
            let mut item_xml = String::new();
            // A page of up to MaxEntriesReturned messages with MIME content
            // would multiply the per-message ceiling (50 x 34 MiB) into an OOM.
            // The SUM of raw MIME bytes across the page is bounded by the
            // attachment budget; base64 inflation adds the usual ~4/3.
            let mut mime_budget = state.cfg.max_attachment_bytes();
            for email in &emails {
                let jmap_id = email.id.as_deref().unwrap_or("unknown");
                let server_id = crate::email::email_server_id_from_jmap_id(jmap_id);
                let change_key = server_id.clone();
                let mime = if include_mime {
                    match fetch_message_mime(state, auth, &account_id, email).await {
                        Ok(bytes) if bytes.len() <= mime_budget => {
                            mime_budget -= bytes.len();
                            Some(bytes)
                        }
                        Ok(bytes) => {
                            tracing::warn!(
                                item_id = %jmap_id,
                                size = bytes.len(),
                                remaining = mime_budget,
                                "FindItem MIME content exceeds the per-request budget"
                            );
                            return operation_error_response(
                                &EwsAction::FindItem,
                                "ErrorServerBusy",
                                "The requested MIME content exceeds the per-request limit",
                                StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, item_id = %jmap_id, "Failed to fetch MIME content for FindItem");
                            return operation_error_response(
                                &EwsAction::FindItem,
                                "ErrorServerBusy",
                                "Failed to read a message's MIME content",
                                StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                    }
                } else {
                    None
                };
                item_xml.push_str(&crate::email::render_jmap_email_as_ews_message_with_mime(
                    email,
                    &server_id,
                    &change_key,
                    mime.as_deref(),
                ));
            }
            let includes_last = if offset as u64 + emails.len() as u64 >= total_items {
                "true"
            } else {
                "false"
            };
            let response = format!(
                r#"<m:FindItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView="{}" IncludesLastItemInRange="{}" IndexedPagingOffset="{}"><t:Items>{}</t:Items></m:RootFolder></m:FindItemResponseMessage></m:ResponseMessages></m:FindItemResponse>"#,
                EWS_MSG_NS,
                EWS_TYPE_NS,
                total_items,
                includes_last,
                offset + emails.len(),
                item_xml
            );
            soap_ok(response)
        }
        Err(e) => {
            tracing::error!(error = %e, "Failed to fetch emails from JMAP for FindItem");
            operation_error_response(
                &EwsAction::FindItem,
                "ErrorInternalServerError",
                "Failed to fetch email items",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    }
}

/// Fetch every contact in the user's addressbook: JMAP Contacts (RFC 9610)
/// first when preferred and advertised, CardDAV as the fallback. A genuine
/// capability miss degrades to CardDAV, but a JMAP backend OUTAGE is returned
/// as the retryable EWS error `action` would send — publishing a CardDAV
/// snapshot would change the client-visible contact identity. On total failure
/// the returned `Response` is the EWS error to send.
async fn fetch_all_contacts(
    state: &Arc<AppState>,
    auth: &AuthContext,
    action: &EwsAction,
) -> Result<Vec<crate::carddav::Contact>, Box<Response>> {
    match crate::contacts::jmap_contacts_backend(
        state,
        &auth.username,
        auth.password.expose_secret(),
    )
    .await
    {
        crate::contacts::ContactsBackend::Jmap => {
            let Some(jmap) = state.jmap_client.as_ref() else {
                tracing::warn!(
                    "JMAP contacts backend selected without a shared client; returning retryable error"
                );
                return Err(Box::new(operation_error_response(
                    action,
                    "ErrorServerBusy",
                    "Contacts backend temporarily unavailable; retry shortly",
                    StatusCode::SERVICE_UNAVAILABLE,
                )));
            };
            match crate::contacts::list_contacts_jmap(
                jmap,
                &auth.username,
                auth.password.expose_secret(),
            )
            .await
            {
                Ok(list) => return Ok(list),
                // JMAP was selected: a transient read failure must be retried,
                // not replaced by a CardDAV snapshot with different ServerIds.
                Err(e) => {
                    tracing::warn!(error = %e, "JMAP contacts list failed; returning retryable error");
                    return Err(Box::new(operation_error_response(
                        action,
                        "ErrorServerBusy",
                        "Contacts backend temporarily unavailable; retry shortly",
                        StatusCode::SERVICE_UNAVAILABLE,
                    )));
                }
            }
        }
        crate::contacts::ContactsBackend::BackendUnavailable => {
            return Err(Box::new(operation_error_response(
                action,
                "ErrorServerBusy",
                "Contacts backend temporarily unavailable; retry shortly",
                StatusCode::SERVICE_UNAVAILABLE,
            )));
        }
        crate::contacts::ContactsBackend::Carddav => {}
    }

    let carddav = match state.carddav_client.as_ref() {
        Some(c) => c,
        None => {
            return Err(Box::new(operation_error_response(
                action,
                "ErrorInternalServerError",
                "Contacts backend not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };
    match carddav
        .list_contacts(&auth.username, auth.password.expose_secret(), None)
        .await
    {
        Ok((list, _)) => Ok(list),
        Err(e) => {
            tracing::error!(error = %e, "CardDAV list_contacts failed");
            Err(Box::new(operation_error_response(
                action,
                "ErrorInternalServerError",
                "Failed to fetch contacts",
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
    }
}

/// Derive the stable EWS ServerId and content-derived ChangeKey for a contact.
/// Delegates to the shared contact-identity helpers so every producer (create,
/// re-list, sync) agrees on the same id and change key.
fn contact_ids(contact: &crate::carddav::Contact) -> (String, String) {
    let server_id = crate::contacts::contact_server_id(&contact.href);
    let change_key =
        crate::contacts::contact_change_key(&server_id, contact.etag.as_deref(), &contact.vcard);
    (server_id, change_key)
}

/// Fetch a contact's latest vCard from the backend its `contact_map` row lives
/// on (JMAP Contacts or CardDAV), falling back to the stored copy when the live
/// read fails or the backend is not configured.
async fn fetch_contact_vcard(
    state: &Arc<AppState>,
    auth: &AuthContext,
    row: &crate::storage::ContactRow,
    want_photo: bool,
) -> Option<String> {
    if row.carddav_href.starts_with("jmap://") {
        return match state.jmap_client.as_ref() {
            Some(jmap) => match crate::contacts::get_contact_vcard_jmap_opt(
                jmap,
                &auth.username,
                auth.password.expose_secret(),
                &row.carddav_href,
                want_photo,
                state.cfg.max_attachment_bytes(),
            )
            .await
            {
                Ok(Some(v)) => Some(v),
                _ => row.vcard.clone(),
            },
            None => row.vcard.clone(),
        };
    }
    let Some(carddav) = state.carddav_client.as_ref() else {
        return row.vcard.clone();
    };
    match carddav
        .client
        .get(format!(
            "{}{}",
            carddav.addressbook_home(&auth.username),
            row.carddav_href
        ))
        .basic_auth(&auth.username, Some(auth.password.expose_secret()))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp.text().await.ok(),
        _ => row.vcard.clone(),
    }
}

/// Handle EWS FindItem for Contacts. JMAP Contacts (RFC 9610) is the primary
/// backend; CardDAV is the fallback (AUDIT3.MD #3: CardDAV base path and the
/// JMAP-first mandate).
async fn handle_find_contacts_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let owner = owner_from_username(&auth.username);
    let max = extract_int(body, b"MaxEntriesReturned", 100);
    let offset = extract_int(body, b"Offset", 0);
    let shape = requested_item_shape(body);

    let contacts = match fetch_all_contacts(state, auth, &EwsAction::FindItem).await {
        Ok(list) => list,
        Err(resp) => return *resp,
    };

    // Map server IDs from DB, but for FindItem we can use the backend href to
    // derive stable IDs. We'll generate a server_id like "contact-{hash}" but
    // ensure consistency across calls.
    let total_items = contacts.len();
    let paged_contacts = contacts
        .into_iter()
        .skip(offset)
        .take(max)
        .collect::<Vec<_>>();

    let mut items_xml = String::new();
    let mut actual_count = 0;
    for contact in paged_contacts.iter() {
        let (server_id, change_key) = contact_ids(contact);

        // Register/update this contact mapping in the database to support subsequent GetItem/UpdateItem/DeleteItem
        if let Err(e) = state
            .storage
            .upsert_contact(
                owner,
                &contact.href,
                &server_id,
                contact.etag.as_deref(),
                Some(&contact.vcard),
            )
            .await
        {
            tracing::warn!(?server_id, error = %e, "Failed to upsert contact mapping in DB, skipping this contact in FindItem");
            // Skip this contact - without DB mapping, subsequent Get/Update/Delete will fail
            continue;
        }

        // Parse vCard to extract properties for EWS Contact shape
        let vcard = parse_vcard_from_data(&contact.vcard).unwrap_or_else(|_| {
            warn!(href = %contact.href, "Failed to parse vCard for contact");
            Vcard::default()
        });

        // Build Contact XML per EWS schema
        let contact_xml = render_ews_contact(
            &server_id,
            &change_key,
            &vcard,
            shape,
            requested_contact_photo(body),
            requested_field_uri(body, "contacts:HasPicture"),
        );
        items_xml.push_str(&contact_xml);
        actual_count += 1;
    }

    let response = format!(
        r#"<m:FindItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView="{}" IncludesLastItemInRange="{}" IndexedPagingOffset="{}"><t:Items>{}</t:Items></m:RootFolder></m:FindItemResponseMessage></m:ResponseMessages></m:FindItemResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        actual_count,
        if offset + actual_count >= total_items {
            "true"
        } else {
            "false"
        },
        offset,
        items_xml
    );
    soap_ok(response)
}

/// Handle EWS GetItem for Contacts using CardDAV.
async fn handle_get_contact_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Extract ItemId(s) from request
    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(error = %e, "XML parse error in GetItem");
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorSchemaValidation",
                "Invalid XML",
                StatusCode::BAD_REQUEST,
            );
        }
    };

    let mut item_ids = Vec::new();
    for node in doc.descendants() {
        if node.has_tag_name("ItemId")
            && let Some(id) = node.attribute("Id")
        {
            item_ids.push(id.to_string());
        }
    }

    if item_ids.is_empty() {
        return operation_error_response(
            &EwsAction::GetItem,
            "ErrorInvalidItemId",
            "No ItemId provided",
            StatusCode::OK,
        );
    }

    let shape = requested_item_shape(body);
    let photo_requested = requested_contact_photo(body);
    let has_picture_requested = requested_field_uri(body, "contacts:HasPicture");
    let mut items_xml = String::new();

    for server_id in item_ids {
        if let Some(contact_xml) = contact_get_item_xml(
            state,
            auth,
            &server_id,
            shape,
            photo_requested,
            has_picture_requested,
        )
        .await
        {
            items_xml.push_str(&contact_xml);
        }
    }

    if items_xml.is_empty() {
        return operation_error_response(
            &EwsAction::GetItem,
            "ErrorInvalidItemId",
            "No valid contacts found",
            StatusCode::OK,
        );
    }

    let response = format!(
        r#"<m:GetItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:GetItemResponseMessage></m:ResponseMessages></m:GetItemResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, items_xml
    );
    soap_ok(response)
}

/// Render one `<t:Contact>` for GetItem from the mapping row for `server_id`,
/// or `None` when the contact is unknown or its lookup failed.
async fn contact_get_item_xml(
    state: &Arc<AppState>,
    auth: &AuthContext,
    server_id: &str,
    shape: ItemShape,
    photo_requested: bool,
    has_picture_requested: bool,
) -> Option<String> {
    let row = match state.storage.get_contact(&auth.username, server_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            tracing::warn!(?server_id, "Contact not found for GetItem");
            return None;
        }
        Err(e) => {
            tracing::error!(error = %e, ?server_id, "DB error fetching contact");
            return None;
        }
    };

    // Only pay for the photo blob when the shape actually renders it: a plain
    // IdOnly request stays metadata-only. Without this, the live single-card
    // read returns a photo-LESS vCard and GetItem omits both HasPicture and an
    // explicitly requested Photo (the cached row vCard is not consulted once
    // the live read succeeds).
    let needs_photo = shape != ItemShape::IdOnly || photo_requested || has_picture_requested;
    let vcard_str = fetch_contact_vcard(state, auth, &row, needs_photo).await;
    let vcard = vcard_str
        .as_ref()
        .and_then(|s| parse_vcard_from_data(s).ok())
        .unwrap_or_else(Vcard::default);

    // Match the ChangeKey derivation used by FindItem so a client that
    // round-trips an ItemId from FindItem sees a stable key.
    let change_key = crate::contacts::contact_change_key(
        &row.server_id,
        row.etag.as_deref(),
        vcard_str.as_deref().unwrap_or(""),
    );
    Some(render_ews_contact(
        &row.server_id,
        &change_key,
        &vcard,
        shape,
        photo_requested,
        has_picture_requested,
    ))
}

/// Render a vCard as an EWS Contact element.
fn render_ews_contact(
    server_id: &str,
    change_key: &str,
    vcard: &Vcard,
    shape: ItemShape,
    photo_requested: bool,
    has_picture_requested: bool,
) -> String {
    // Determine display name: use full_name if non-empty, else N property
    let display_name = vcard
        .full_name()
        .or_else(|| vcard.name())
        .unwrap_or_default();
    let email = vcard.emails().first().copied().unwrap_or("");
    let phone = vcard.phones().first().copied().unwrap_or("");
    // ORG value is components joined by ';'
    let org = vcard
        .org()
        .as_deref()
        .map(|o| o.join(";"))
        .unwrap_or_default();
    let title = vcard.title().unwrap_or("");

    let mut xml = String::new();
    xml.push_str("<t:Contact>");
    let _ = write!(
        xml,
        "<t:ItemId Id=\"{}\" ChangeKey=\"{}\"/>",
        xml_escape(server_id),
        xml_escape(change_key)
    );
    if !display_name.is_empty() {
        let _ = write!(
            xml,
            "<t:DisplayName>{}</t:DisplayName>",
            xml_escape(display_name)
        );
    }
    // [MS-OXWSCONT] §3.1.4.1.3.1 `ContactItemType` is an `xs:sequence`:
    // DisplayName, CompanyName, EmailAddresses, PhoneNumbers, JobTitle,
    // HasPicture, … Notes, Photo. The children MUST be emitted in that order —
    // a schema-validating client rejects a CompanyName that follows
    // EmailAddresses.
    if !org.is_empty() {
        let _ = write!(xml, "<t:CompanyName>{}</t:CompanyName>", xml_escape(&org));
    }
    if !email.is_empty() {
        let _ = write!(
            xml,
            "<t:EmailAddresses><t:Entry Key=\"EmailAddress1\">{}</t:Entry></t:EmailAddresses>",
            xml_escape(email)
        );
    }
    if !phone.is_empty() {
        let _ = write!(
            xml,
            "<t:PhoneNumbers><t:Entry Key=\"Phone\">{}</t:Entry></t:PhoneNumbers>",
            xml_escape(phone)
        );
    }
    if !title.is_empty() {
        let _ = write!(xml, "<t:JobTitle>{}</t:JobTitle>", xml_escape(title));
    }
    // AUDIT.MD §28: expose the contact photo. `HasPicture` is cheap and lets
    // FindItem results show an avatar; the full base64 `Photo` is only sent
    // for an explicit AllProperties (GetItem) request — or when the client
    // asked for `contacts:Photo` by FieldURI — to keep FindItem light. An
    // explicit `contacts:HasPicture` selection under IdOnly asks for the
    // INDICATOR alone, never the bytes.
    if (shape != ItemShape::IdOnly || photo_requested || has_picture_requested)
        && let Some((bytes, _mime)) = vcard.photo().and_then(crate::contacts::decode_photo_data)
    {
        let _ = write!(xml, "<t:HasPicture>true</t:HasPicture>");
        if shape == ItemShape::AllProperties || photo_requested {
            let _ = write!(xml, "<t:Photo>{}</t:Photo>", STANDARD.encode(&bytes));
        }
    }
    // Add more fields as needed: Addresses, ImAddress, etc.
    xml.push_str("</t:Contact>");
    xml
}

/// Fields parsed from an EWS CreateItem `<t:Contact>` element.
struct CreateContactFields {
    display_name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    organization: Option<String>,
    title: Option<String>,
}

/// Extract the contact fields the create path maps into a vCard.
fn parse_create_contact_fields(doc: &roxmltree::Document<'_>) -> CreateContactFields {
    let mut fields = CreateContactFields {
        display_name: None,
        email: None,
        phone: None,
        organization: None,
        title: None,
    };
    for node in doc.descendants() {
        match node.tag_name().name() {
            "DisplayName" => fields.display_name = node.text().map(str::to_string),
            "EmailAddresses" => {
                fields.email = entry_text(node, "EmailAddress1");
            }
            "PhoneNumbers" => {
                fields.phone = entry_text(node, "Phone");
            }
            "CompanyName" => fields.organization = node.text().map(str::to_string),
            "JobTitle" => fields.title = node.text().map(str::to_string),
            _ => {}
        }
    }
    fields
}

/// The text of the `<Entry Key="{key}">` child of `parent`, if present.
fn entry_text(parent: roxmltree::Node<'_, '_>, key: &str) -> Option<String> {
    parent
        .children()
        .find(|e| e.has_tag_name("Entry") && e.attribute("Key") == Some(key))
        .and_then(|e| e.text().map(str::to_string))
}

/// Handle EWS CreateItem for Contacts. JMAP Contacts (RFC 9610) is the
/// primary backend; CardDAV is the fallback.
async fn handle_create_contact_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Parse the <t:Contact> element from request
    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(error = %e, "XML parse error in CreateItem Contact");
            return operation_error_response(
                &EwsAction::CreateItem,
                "ErrorSchemaValidation",
                "Invalid XML",
                StatusCode::BAD_REQUEST,
            );
        }
    };

    // Extract contact fields
    let fields = parse_create_contact_fields(&doc);

    // Build vCard
    let uid = uuid::Uuid::new_v4().to_string();
    let vcard_str = match crate::vcard::build_vcard(
        &uid,
        fields.display_name.as_deref().unwrap_or(""),
        fields.email.as_deref(),
        fields.phone.as_deref(),
        fields.organization.as_deref(),
        fields.title.as_deref(),
    ) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "Failed to build vCard");
            return operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "Failed to build contact",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Create the contact: JMAP Contacts first (RFC 9610), CardDAV fallback on a
    // genuine capability miss. A JMAP backend outage is returned as a retryable
    // error rather than creating the contact under a CardDAV identity a later
    // JMAP-backed read would not recognise.
    let (server_id, change_key) = match create_contact_item_backend(state, auth, &vcard_str).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    publish_event(
        state,
        NotificationEvent::ItemCreated {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Contacts),
            item_id: server_id.clone(),
            change_key: change_key.clone(),
        },
    );
    let response_xml = format!(
        r#"<m:CreateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CreateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Contact><t:ItemId Id="{}" ChangeKey="{}"/></t:Contact></m:Items></m:CreateItemResponseMessage></m:ResponseMessages></m:CreateItemResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, server_id, change_key
    );
    soap_ok(response_xml)
}

/// Create a contact on the selected backend and return `(server_id,
/// change_key)`, where the change key matches the one FindItem, GetItem and
/// SyncFolderItems will report for the same unchanged contact.
async fn create_contact_item_backend(
    state: &Arc<AppState>,
    auth: &AuthContext,
    vcard_str: &str,
) -> Result<(String, String), Box<Response>> {
    match crate::contacts::jmap_contacts_backend(
        state,
        &auth.username,
        auth.password.expose_secret(),
    )
    .await
    {
        crate::contacts::ContactsBackend::Jmap => {
            match crate::contacts::create_contact_jmap(
                state,
                &auth.username,
                auth.password.expose_secret(),
                vcard_str,
            )
            .await
            {
                Ok((sid, stored)) => {
                    let etag = state
                        .storage
                        .get_contact(&auth.username, &sid)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|r| r.etag);
                    let change_key =
                        crate::contacts::contact_change_key(&sid, etag.as_deref(), &stored);
                    Ok((sid, change_key))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "JMAP create contact failed; returning retryable error");
                    Err(Box::new(operation_error_response(
                        &EwsAction::CreateItem,
                        "ErrorServerBusy",
                        "Contacts backend temporarily unavailable; retry shortly",
                        StatusCode::SERVICE_UNAVAILABLE,
                    )))
                }
            }
        }
        crate::contacts::ContactsBackend::BackendUnavailable => {
            Err(Box::new(operation_error_response(
                &EwsAction::CreateItem,
                "ErrorServerBusy",
                "Contacts backend temporarily unavailable; retry shortly",
                StatusCode::SERVICE_UNAVAILABLE,
            )))
        }
        crate::contacts::ContactsBackend::Carddav => {
            match create_contact_carddav(state, auth, vcard_str).await {
                Ok((sid, etag)) => {
                    let etag_opt = (!etag.is_empty()).then_some(etag.as_str());
                    let change_key = crate::contacts::contact_change_key(&sid, etag_opt, vcard_str);
                    Ok((sid, change_key))
                }
                Err(resp) => Err(resp),
            }
        }
    }
}

/// Create a contact via CardDAV, storing the mapping. Returns
/// `(server_id, etag)`; on failure returns the error `Response` to send.
async fn create_contact_carddav(
    state: &Arc<AppState>,
    auth: &AuthContext,
    vcard_str: &str,
) -> Result<(String, String), Box<Response>> {
    let carddav = match state.carddav_client.as_ref() {
        Some(c) => c,
        None => {
            return Err(Box::new(operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "Contacts backend not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };

    let (href, etag) = match carddav
        .create_contact(&auth.username, auth.password.expose_secret(), vcard_str)
        .await
    {
        Ok(res) => res,
        Err(e) => {
            tracing::error!(error = %e, "CardDAV create_contact failed");
            return Err(Box::new(operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "Failed to create contact on CardDAV",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };

    let server_id = crate::contacts::contact_server_id(&href);
    if let Err(e) = state
        .storage
        .insert_contact(
            &auth.username,
            &href,
            &server_id,
            Some(etag.as_str()),
            Some(vcard_str),
        )
        .await
    {
        tracing::error!(error = %e, "Failed to store contact in DB");
        // Continue anyway; we have the contact on server.
    }
    Ok((server_id, etag))
}

/// Handle EWS UpdateItem for Contacts. JMAP Contacts (RFC 9610) is the
/// primary backend; CardDAV is the fallback.
async fn handle_update_contact_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Extract ItemId/@Id
    let item_id = extract_first_attr(body, b"ItemId", b"Id");
    if item_id.as_deref().map(|s| s.is_empty()).unwrap_or(true) {
        return operation_error_response(
            &EwsAction::UpdateItem,
            "ErrorInvalidIdMalformed",
            "UpdateItem requires ItemId/@Id",
            StatusCode::OK,
        );
    }

    // Look up contact by server_id to get href and etag
    let db_contact = match state
        .storage
        .get_contact(&auth.username, item_id.as_deref().unwrap_or_default())
        .await
    {
        Ok(Some(contact)) => contact,
        Ok(None) => {
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorItemNotFound",
                "Contact not found",
                StatusCode::OK,
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "DB error fetching contact");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "Database error",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Parse updates from the <t:Contact> element
    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            tracing::error!(error = %e, "XML parse error in UpdateItem Contact");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorSchemaValidation",
                "Invalid XML",
                StatusCode::BAD_REQUEST,
            );
        }
    };

    // Load existing vCard: prefer the live backend copy, falling back to the
    // stored copy when the live read fails.
    let vcard_str: String = if db_contact.carddav_href.starts_with("jmap://") {
        match state.jmap_client.as_ref() {
            Some(jmap) => match crate::contacts::get_contact_vcard_jmap(
                jmap,
                &auth.username,
                auth.password.expose_secret(),
                &db_contact.carddav_href,
            )
            .await
            {
                Ok(Some(v)) => v,
                _ => db_contact.vcard.clone().unwrap_or_default(),
            },
            None => db_contact.vcard.clone().unwrap_or_default(),
        }
    } else if let Some(carddav) = state.carddav_client.as_ref() {
        // Try fetching from CardDAV
        let url = format!(
            "{}{}",
            carddav.addressbook_home(&auth.username),
            db_contact.carddav_href
        );
        let resp = match carddav
            .client
            .get(&url)
            .basic_auth(&auth.username, Some(auth.password.expose_secret()))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => {
                return operation_error_response(
                    &EwsAction::UpdateItem,
                    "ErrorInternalServerError",
                    "Failed to fetch existing contact",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
        if resp.status().is_success() {
            resp.text().await.ok().unwrap_or_default()
        } else {
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "Failed to fetch existing contact",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    } else {
        db_contact.vcard.clone().unwrap_or_default()
    };

    // Parse into mutable vCard using vcard::parser? The vcard crate may not provide mutable builder.
    // We'll re-build vCard by merging old + new manually.
    let mut old_vcard = match parse_vcard_from_data(&vcard_str) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "Failed to parse existing vCard");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "Invalid existing vCard",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Extract updates
    let mut new_display_name = None;
    let mut new_email = None;
    let mut new_phone = None;
    let mut new_org = None;
    let mut new_title = None;

    for node in doc.descendants() {
        match node.tag_name().name() {
            "DisplayName" => new_display_name = node.text().map(str::to_string),
            "EmailAddresses" => {
                for entry in node.children() {
                    if entry.has_tag_name("Entry")
                        && entry.attribute("Key") == Some("EmailAddress1")
                    {
                        new_email = entry.text().map(str::to_string);
                    }
                }
            }
            "PhoneNumbers" => {
                for entry in node.children() {
                    if entry.has_tag_name("Entry") && entry.attribute("Key") == Some("Phone") {
                        new_phone = entry.text().map(str::to_string);
                    }
                }
            }
            "CompanyName" => new_org = node.text().map(str::to_string),
            "JobTitle" => new_title = node.text().map(str::to_string),
            _ => {}
        }
    }

    // Apply updates: if a field is present in the request, replace; else keep existing.
    if let Some(name) = new_display_name {
        // Update the FN property in vcard
        let mut fn_found = false;
        for prop in &mut old_vcard.properties {
            if let vcard::Property::Fn(fn_val) = prop {
                fn_val.value = name.clone();
                fn_found = true;
            }
        }
        if !fn_found {
            old_vcard
                .properties
                .push(vcard::Property::Fn(vcard::Fn { value: name }));
        }
    }

    if let Some(email) = new_email {
        // Replace or add EMAIL property
        old_vcard
            .properties
            .retain(|p| !matches!(p, vcard::Property::Email(_)));
        old_vcard
            .properties
            .push(vcard::Property::Email(vcard::Email {
                email,
                ..Default::default()
            }));
    }

    if let Some(phone) = new_phone {
        old_vcard
            .properties
            .retain(|p| !matches!(p, vcard::Property::Tel(_)));
        let tel = vcard::Tel {
            number: phone,
            params: vec![
                vcard::Parameter::Type(vcard::Type::WORK.to_string()),
                vcard::Parameter::Type(vcard::Type::VOICE.to_string()),
            ],
        };
        old_vcard.properties.push(vcard::Property::Tel(tel));
    }

    if let Some(org) = new_org {
        old_vcard
            .properties
            .retain(|p| !matches!(p, vcard::Property::Org(_)));
        old_vcard
            .properties
            .push(vcard::Property::Org(vcard::Org { value: vec![org] }));
    }

    if let Some(title) = new_title {
        old_vcard
            .properties
            .retain(|p| !matches!(p, vcard::Property::Title(_)));
        old_vcard
            .properties
            .push(vcard::Property::Title(vcard::Title { value: title }));
    }

    // Serialize updated vCard
    let updated_vcard_str = old_vcard.to_string();

    // Write through the backend the contact lives on: JMAP Contacts first
    // (href `jmap://…`), CardDAV otherwise. An EWS UpdateItem is a full
    // replace, so no EAS field-class merge set is passed.
    let new_etag: Option<String> = if db_contact.carddav_href.starts_with("jmap://") {
        match crate::contacts::update_contact_jmap(
            state,
            &auth.username,
            auth.password.expose_secret(),
            item_id.as_deref().unwrap_or_default(),
            &updated_vcard_str,
            &HashSet::new(),
        )
        .await
        {
            Ok((etag, _stored)) => etag,
            Err(e) => {
                tracing::error!(error = %e, "JMAP update contact failed");
                return operation_error_response(
                    &EwsAction::UpdateItem,
                    "ErrorInternalServerError",
                    "Failed to update contact",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    } else {
        let carddav = match state.carddav_client.as_ref() {
            Some(c) => c,
            None => {
                return operation_error_response(
                    &EwsAction::UpdateItem,
                    "ErrorInternalServerError",
                    "Contacts backend not configured",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
        // PUT to CardDAV with If-Match header (use stored etag if available)
        let url = format!(
            "{}{}",
            carddav.addressbook_home(&auth.username),
            db_contact.carddav_href
        );
        let mut request = carddav
            .client
            .put(&url)
            .basic_auth(&auth.username, Some(auth.password.expose_secret()))
            .header("Content-Type", "text/vcard; charset=utf-8")
            .body(updated_vcard_str.clone());

        if let Some(ref etag) = db_contact.etag {
            request = request.header("If-Match", format!("\"{}\"", etag));
        }

        let response = match request.send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::error!(error = %e, "CardDAV PUT failed");
                return operation_error_response(
                    &EwsAction::UpdateItem,
                    "ErrorInternalServerError",
                    "Failed to update contact on CardDAV",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            if status == StatusCode::PRECONDITION_FAILED {
                return operation_error_response(
                    &EwsAction::UpdateItem,
                    "ErrorInvalidChangeKey",
                    "ChangeKey mismatch",
                    StatusCode::OK,
                );
            }
            tracing::error!(status = %status, "CardDAV update failed");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "CardDAV update contact failed",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }

        let etag = response
            .headers()
            .get("ETag")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.trim_matches('"').to_string());

        if let Err(e) = state
            .storage
            .update_contact(
                &auth.username,
                item_id.as_deref().unwrap_or_default(),
                etag.as_deref(),
                Some(updated_vcard_str.as_str()),
            )
            .await
        {
            tracing::error!(error = %e, "Failed to update contact in DB");
        }
        etag
    };

    publish_event(
        state,
        NotificationEvent::ItemModified {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Contacts),
            item_id: item_id.clone().unwrap_or_default(),
            change_key: new_etag.clone().unwrap_or_default(),
        },
    );

    let response_xml = format!(
        r#"<m:UpdateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:UpdateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:UpdateItemResponseMessage></m:ResponseMessages></m:UpdateItemResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(response_xml)
}

/// Handle EWS DeleteItem for Contacts. JMAP Contacts (RFC 9610) is the
/// primary backend; CardDAV is the fallback.
async fn handle_delete_contact_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Extract ItemId/@Id
    let item_id = extract_first_attr(body, b"ItemId", b"Id");
    if item_id.as_deref().map(|s| s.is_empty()).unwrap_or(true) {
        return operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorInvalidIdMalformed",
            "DeleteItem requires ItemId/@Id",
            StatusCode::OK,
        );
    }

    // Look up contact to get href and etag
    let db_contact = match state
        .storage
        .get_contact(&auth.username, item_id.as_deref().unwrap_or_default())
        .await
    {
        Ok(Some(contact)) => contact,
        Ok(None) => {
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorItemNotFound",
                "Contact not found",
                StatusCode::OK,
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "DB error fetching contact");
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "Database error",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Delete through the backend the contact lives on: JMAP Contacts first
    // (href `jmap://…`), CardDAV otherwise.
    if db_contact.carddav_href.starts_with("jmap://") {
        if let Err(e) = crate::contacts::delete_contact_jmap(
            state,
            &auth.username,
            auth.password.expose_secret(),
            item_id.as_deref().unwrap_or_default(),
        )
        .await
        {
            tracing::error!(error = %e, "JMAP delete contact failed");
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "Failed to delete contact",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
        publish_event(
            state,
            NotificationEvent::ItemDeleted {
                owner: auth.username.clone(),
                folder_id: folder_id_for(&auth.username, DistinguishedFolder::Contacts),
                item_id: item_id.clone().unwrap_or_default(),
            },
        );
        let response_xml = format!(
            r#"<m:DeleteItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:DeleteItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:DeleteItemResponseMessage></m:ResponseMessages></m:DeleteItemResponse>"#,
            EWS_MSG_NS, EWS_TYPE_NS
        );
        return soap_ok(response_xml);
    }

    let carddav = match state.carddav_client.as_ref() {
        Some(c) => c,
        None => {
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "Contacts backend not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // DELETE from CardDAV with If-Match if etag available
    let url = format!(
        "{}{}",
        carddav.addressbook_home(&auth.username),
        db_contact.carddav_href
    );
    let mut request = carddav
        .client
        .delete(&url)
        .basic_auth(&auth.username, Some(auth.password.expose_secret()));

    if let Some(ref etag) = db_contact.etag {
        request = request.header("If-Match", format!("\"{}\"", etag));
    }

    let response = match request.send().await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!(error = %e, "CardDAV DELETE failed");
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "Failed to delete contact on CardDAV",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        if status == StatusCode::PRECONDITION_FAILED {
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInvalidChangeKey",
                "ChangeKey mismatch",
                StatusCode::OK,
            );
        }
        tracing::error!(status = %status, "CardDAV delete failed");
        return operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorInternalServerError",
            "CardDAV delete contact failed",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }

    // Remove from DB
    if let Err(e) = state
        .storage
        .delete_contact(&auth.username, item_id.as_deref().unwrap_or_default())
        .await
    {
        tracing::error!(error = %e, "Failed to delete contact from DB");
        // Continue anyway; contact already deleted on server.
    }
    publish_event(
        state,
        NotificationEvent::ItemDeleted {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Contacts),
            item_id: item_id.clone().unwrap_or_default(),
        },
    );

    let response_xml = format!(
        r#"<m:DeleteItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:DeleteItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:DeleteItemResponseMessage></m:ResponseMessages></m:DeleteItemResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(response_xml)
}

async fn handle_find_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let owner = owner_from_username(&auth.username);
    if let Err(resp) = validate_requested_folder(&EwsAction::FindItem, owner, body) {
        return *resp;
    }

    // Determine the distinguished folder being queried
    let distinguished_str = extract_first_attr(body, b"DistinguishedFolderId", b"Id")
        .unwrap_or_else(|| "calendar".to_string());
    let folder =
        parse_distinguished_folder_id(&distinguished_str).unwrap_or(DistinguishedFolder::Calendar);

    // Email folders — route to JMAP
    if folder.is_email() && state.cfg.email_enabled && state.jmap_client.is_some() {
        return handle_find_email_item(state, auth, body, &folder).await;
    }

    // Contacts folder — route to CardDAV
    if matches!(folder, DistinguishedFolder::Contacts) {
        return handle_find_contacts_item(state, auth, body).await;
    }

    // Calendar items — existing CalDAV path
    let max = extract_int(body, b"MaxEntriesReturned", 50);
    let offset = extract_int(body, b"Offset", 0);
    let traversal = extract_first_attr(body, b"IndexedPageItemView", b"BasePoint")
        .unwrap_or_else(|| "Beginning".to_string());
    if max == 0 || max > 512 {
        return operation_error_response(
            &EwsAction::FindItem,
            "ErrorInvalidPagingMaxRows",
            "MaxEntriesReturned must be between 1 and 512",
            StatusCode::OK,
        );
    }
    if traversal != "Beginning" {
        return operation_error_response(
            &EwsAction::FindItem,
            "ErrorInvalidIndexedPagingParameters",
            "Only IndexedPageItemView BasePoint=Beginning is supported",
            StatusCode::OK,
        );
    }
    let view_window = parse_calendar_view_window(body);
    let shape = requested_item_shape(body);
    let items =
        match load_current_calendar_items(state, owner, auth.password.expose_secret(), view_window)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "An internal error occurred while querying items");
                return operation_error_response(
                    &EwsAction::FindItem,
                    "ErrorInternalServerError",
                    "An internal error occurred while querying items",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
    let folder_id = folder_id_for_owner(owner);
    let total_items = items.len();
    let paged = items.into_iter().skip(offset).take(max).collect::<Vec<_>>();
    let mut item_xml = String::new();
    for current in &paged {
        let ck = changekey_for_item(&current.row);
        let att_list = state
            .attachment_manager
            .get_attachments_for_item(owner, &current.row.server_id)
            .await
            .unwrap_or_default();
        let has_atts = !att_list.is_empty();
        let att_summaries: Vec<_> = att_list.iter().map(|a| a.to_ews_summary()).collect();
        let att_ref = if att_summaries.is_empty() {
            None
        } else {
            Some(att_summaries.as_slice())
        };
        item_xml.push_str(&render_ews_calendar_item_xml_with_shape(
            &current.row.server_id,
            &ck,
            &current.item,
            shape,
            has_atts,
            att_ref,
        ));
    }
    let includes_last = if offset + paged.len() >= total_items {
        "true"
    } else {
        "false"
    };
    let next_offset = offset + paged.len();
    if let Err(e) = state
        .storage
        .set_ews_sync_state(owner, &folder_id, &format!("offset:{}", next_offset))
        .await
    {
        tracing::warn!(folder_id = %folder_id, error = %e, "Failed to set EWS sync state in FindItem");
    }
    let response = format!(
        r#"<m:FindItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView="{}" IncludesLastItemInRange="{}" IndexedPagingOffset="{}"><t:Items>{}</t:Items></m:RootFolder></m:FindItemResponseMessage></m:ResponseMessages></m:FindItemResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, total_items, includes_last, next_offset, item_xml
    );
    soap_ok(response)
}

/// AUDIT.md §16 — parse the `IncludeMimeContent` child of the GetItem
/// `ItemShape` ([MS-OXWSMSG] §2.2.4.1). Accepts the xs:boolean forms `true`
/// and `1`; absent or `false` keeps the metadata-only response.
fn include_mime_content_requested(body: &str) -> bool {
    extract_first_tag_text(body, b"IncludeMimeContent")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1"))
        .unwrap_or(false)
}

/// Fetch the complete RFC 5322 source of a message from the JMAP `Blob`
/// endpoint. Fails closed when the backend cannot produce the whole blob:
/// a partial `<t:MimeContent>` would corrupt every client that saves or
/// forwards the message.
async fn fetch_message_mime(
    state: &Arc<AppState>,
    auth: &AuthContext,
    account_id: &str,
    email: &crate::jmap::JmapEmail,
) -> anyhow::Result<Vec<u8>> {
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not configured"))?;
    let blob_id = email
        .blob_id
        .as_deref()
        .ok_or_else(|| anyhow!("message has no blobId"))?;
    let fetch = jmap
        .download_blob_range(
            account_id,
            blob_id,
            &auth.username,
            &auth.password,
            None,
            state.cfg.max_mime_data_bytes(),
        )
        .await?;
    if !fetch.complete {
        return Err(anyhow!(
            "message blob was only partially read ({} of {:?} bytes)",
            fetch.window.1.saturating_sub(fetch.window.0),
            fetch.total_size
        ));
    }
    Ok(fetch.data)
}

/// Handle EWS GetItem for email messages by routing to JMAP.
///
/// Per MS-OXWSCORE §3.1.4.4, GetItem retrieves the full content of an item.
/// For email messages, we fetch from JMAP and render as EWS MessageType.
async fn handle_get_email_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    item_id: &str,
    include_mime: bool,
) -> Response {
    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorInternalServerError",
                "JMAP client not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "Failed to get JMAP account ID for GetItem email");
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorInternalServerError",
                "Failed to get email account",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Extract JMAP ID from the prefix-based email server ID
    let jmap_id = match crate::email::jmap_id_from_email_server_id(item_id) {
        Some(id) => id.to_string(),
        None => {
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorItemNotFound",
                "Invalid email item ID format",
                StatusCode::OK,
            );
        }
    };
    match jmap
        .get_email(&account_id, &jmap_id, &auth.username, &auth.password, true)
        .await
    {
        Ok(Some(email)) => {
            let server_id = crate::email::email_server_id_from_jmap_id(&jmap_id);
            let change_key = server_id.clone();
            let mime = if include_mime {
                match fetch_message_mime(state, auth, &account_id, &email).await {
                    Ok(bytes) => Some(bytes),
                    Err(e) => {
                        tracing::warn!(error = %e, item_id = %item_id, "Failed to fetch MIME content for GetItem");
                        return operation_error_response(
                            &EwsAction::GetItem,
                            "ErrorServerBusy",
                            "Failed to read the message's MIME content",
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                    }
                }
            } else {
                None
            };
            let item_xml = crate::email::render_jmap_email_as_ews_message_with_mime(
                &email,
                &server_id,
                &change_key,
                mime.as_deref(),
            );
            let response = format!(
                r#"<m:GetItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:GetItemResponseMessage></m:ResponseMessages></m:GetItemResponse>"#,
                EWS_MSG_NS, EWS_TYPE_NS, item_xml
            );
            soap_ok(response)
        }
        Ok(None) => operation_error_response(
            &EwsAction::GetItem,
            "ErrorItemNotFound",
            "Requested email item does not exist",
            StatusCode::OK,
        ),
        Err(e) => {
            tracing::warn!(error = %e, item_id = %item_id, "Failed to fetch email from JMAP for GetItem");
            operation_error_response(
                &EwsAction::GetItem,
                "ErrorItemNotFound",
                "Requested email item does not exist",
                StatusCode::OK,
            )
        }
    }
}

/// C4: Handle EWS AcceptItem/DeclineItem/TentativelyAcceptItem response
/// objects (MS-OXWSMTGS). Outlook sends these inside a `CreateItem` whose
/// `Items` contains one of the three response types referencing the meeting
/// request's `ItemId` via `ReferenceItemId`.
///
/// Flow:
/// 1. Detect the decision (Accept / Tentative / Decline).
/// 2. Resolve `ReferenceItemId` (the meeting-request email) to a JMAP email.
/// 3. Route through the shared idempotent RSVP pipeline
///    (`meeting::rsvp::apply_rsvp`): organizer self-response suppression,
///    duplicate-RSVP idempotence, local attendee-copy PARTSTAT update, and
///    iTIP REPLY / COUNTER delivery to the organizer over SMTP (RFC 6047).
/// 4. Build a CreateItemResponse echoing a new ItemId for the response
///    object (Outlook expects a created item for the meeting-response
///    message class).
async fn handle_meeting_response_object(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    use crate::meeting::response::ResponseDecision;
    use crate::meeting::rsvp::{self, ResolveFailure, RsvpRequest, RsvpSource};

    // Step 1: detect which response object was sent.
    let decision = if body.contains("<t:AcceptItem") {
        ResponseDecision::Accept
    } else if body.contains("<t:TentativelyAcceptItem") {
        ResponseDecision::Tentative
    } else if body.contains("<t:DeclineItem") {
        ResponseDecision::Decline
    } else {
        return operation_error_response(
            &EwsAction::CreateItem,
            "ErrorInvalidRequest",
            "Unrecognized meeting response object",
            StatusCode::BAD_REQUEST,
        );
    };

    // Step 2: locate the referenced meeting-request email ItemId.
    let Some(reference_id) = extract_first_attr(body, b"ReferenceItemId", b"Id") else {
        return operation_error_response(
            &EwsAction::CreateItem,
            "ErrorSchemaValidation",
            "Meeting response object missing ReferenceItemId",
            StatusCode::BAD_REQUEST,
        );
    };

    if !state.cfg.email_enabled {
        return operation_error_response(
            &EwsAction::CreateItem,
            "ErrorInvalidRequest",
            "Email operations are not enabled; meeting responses require the request email",
            StatusCode::FORBIDDEN,
        );
    }

    if state.jmap_client.is_none() {
        return operation_error_response(
            &EwsAction::CreateItem,
            "ErrorInvalidRequest",
            "JMAP not configured for meeting requests",
            StatusCode::FORBIDDEN,
        );
    }

    let password_secret = SecretString::from(auth.password.expose_secret());

    // Resolve the reference id to a JMAP email id. The gateway's `em-`
    // prefixed server ids and bare JMAP ids both identify the meeting-request
    // email.
    let jmap_id = match crate::email::jmap_id_from_email_server_id(&reference_id) {
        Some(id) => id.to_string(),
        None => reference_id.clone(),
    };

    // The response object can carry a reply Body plus a new-time proposal
    // via ProposedStart/ProposedEnd ([MS-OXWSMTGS] §2.2.4.16
    // MeetingRegistrationResponseObjectType — xs:dateTime values). All of
    // them are read from the response object's own XML block: the local-name
    // scan would otherwise match the SOAP envelope's `s:Body` (or any other
    // Body-named element) and leak envelope text into the email.
    let response_object_tag: &[u8] = match decision {
        ResponseDecision::Accept => b"AcceptItem",
        ResponseDecision::Tentative => b"TentativelyAcceptItem",
        ResponseDecision::Decline => b"DeclineItem",
    };
    let response_object = extract_first_tag_block(body, response_object_tag);
    let reply_body_text = response_object.as_deref().and_then(|object_xml| {
        extract_first_tag_text(object_xml, b"Body").filter(|t| !t.trim().is_empty())
    });
    // Both proposed times are needed for the new-time proposal to be
    // delivered ([MS-OXWSMTGS] §2.2.4.16 pairs them); the COUNTER send in
    // the RSVP pipeline requires both.
    let proposed_start = response_object
        .as_deref()
        .and_then(|object_xml| extract_first_tag_text(object_xml, b"ProposedStart"))
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let proposed_end = response_object
        .as_deref()
        .and_then(|object_xml| extract_first_tag_text(object_xml, b"ProposedEnd"))
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let req = RsvpRequest {
        decision,
        // EWS response objects address the series as a whole; Outlook scopes
        // per-instance responses on its own calendar item, not through this
        // operation.
        instance_id: None,
        send_reply: true,
        reply_body_text,
        proposed_start,
        proposed_end,
    };

    // Step 3: the shared RSVP pipeline — idempotent duplicate suppression,
    // organizer self-response guard, local attendee-copy PARTSTAT update, and
    // iTIP delivery to the organizer.
    let source = RsvpSource::Email {
        jmap_email_id: jmap_id,
    };
    let outcome =
        match rsvp::apply_rsvp(state, &auth.username, &password_secret, &source, &req).await {
            Ok(outcome) => outcome,
            Err(failure) => {
                return match failure {
                    ResolveFailure::NotFound => operation_error_response(
                        &EwsAction::CreateItem,
                        "ErrorItemNotFound",
                        "Referenced meeting request email not found",
                        StatusCode::OK,
                    ),
                    ResolveFailure::InvalidItem => operation_error_response(
                        &EwsAction::CreateItem,
                        "ErrorInvalidRequest",
                        "Referenced item is not a meeting request",
                        StatusCode::OK,
                    ),
                    ResolveFailure::ServerError => operation_error_response(
                        &EwsAction::CreateItem,
                        "ErrorInternalServerError",
                        "Failed to resolve the meeting request",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    ),
                };
            }
        };

    if outcome.status != crate::meeting::STATUS_SUCCESS {
        if outcome.self_notify_suppressed {
            // [MS-OXWSCDATA]: "the meeting organizer cannot accept / decline /
            // tentatively accept the meeting. Only attendees can respond to
            // meeting requests."
            let code = match decision {
                ResponseDecision::Accept => "ErrorCalendarIsOrganizerForAccept",
                ResponseDecision::Decline => "ErrorCalendarIsOrganizerForDecline",
                ResponseDecision::Tentative => "ErrorCalendarIsOrganizerForTentative",
            };
            return operation_error_response(
                &EwsAction::CreateItem,
                code,
                "The meeting organizer cannot respond to their own meeting request",
                StatusCode::OK,
            );
        }
        return match outcome.status {
            crate::meeting::STATUS_SERVER_ERROR => operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "Meeting response could not be delivered; retry the operation",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            _ => operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInvalidRequest",
                "The meeting response could not be applied to the referenced item",
                StatusCode::OK,
            ),
        };
    }

    if let Some(mid) = outcome.reply_message_id.as_deref() {
        tracing::info!(
            target: "ews",
            message_id = %mid,
            decision = ?decision,
            "Sent iTIP reply for meeting-response object"
        );
    }
    if let Some(mid) = outcome.counter_message_id.as_deref() {
        tracing::info!(
            target: "ews",
            message_id = %mid,
            decision = ?decision,
            "Sent iTIP counter proposal for meeting-response object"
        );
    }

    // Step 4: build a CreateItemResponse echoing a new ItemId for the
    // response object (Outlook expects a created item for the
    // meeting-response message class).
    let uid_for_id = outcome.calendar_server_id.as_deref().unwrap_or("meeting");
    let new_id = format!(
        "mr-{}-{}",
        uid_for_id,
        chrono::Utc::now().timestamp_millis()
    );
    let change_key = new_id.clone();
    let message_class = match decision {
        ResponseDecision::Accept => "IPM.Schedule.Meeting.Resp.Pos",
        ResponseDecision::Decline => "IPM.Schedule.Meeting.Resp.Neg",
        ResponseDecision::Tentative => "IPM.Schedule.Meeting.Resp.Tent",
    };
    let item_xml = format!(
        r#"<t:CalendarItem><t:ItemId Id="{id}" ChangeKey="{ck}"/><t:ItemClass>{cls}</t:ItemClass></t:CalendarItem>"#,
        id = xml_escape(&new_id),
        ck = xml_escape(&change_key),
        cls = message_class,
    );
    soap_ok(format!(
        r#"<m:CreateItemResponse xmlns:m="{msg_ns}" xmlns:t="{type_ns}"><m:ResponseMessages><m:CreateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{items}</m:Items></m:CreateItemResponseMessage></m:ResponseMessages></m:CreateItemResponse>"#,
        msg_ns = EWS_MSG_NS,
        type_ns = EWS_TYPE_NS,
        items = item_xml,
    ))
}

async fn handle_get_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let item_id = extract_first_attr(body, b"ItemId", b"Id").unwrap_or_default();
    // AUDIT.md §16: `IncludeMimeContent` is an ItemShape child on GetItem.
    // SyncFolderItems deliberately ignores it (Exchange 2013+ behavior,
    // [MS-OXWSCDATA] note 53), so only GetItem/FindItem carry MIME source.
    let include_mime = include_mime_content_requested(body);
    if item_id.is_empty() {
        return operation_error_response(
            &EwsAction::GetItem,
            "ErrorInvalidIdMalformed",
            "GetItem requires ItemId/@Id",
            StatusCode::OK,
        );
    }

    // Check if the request asks for a Message shape (email) rather than CalendarItem
    let is_email_request = body.contains("<t:Message") || body.contains("MessageDisposition");

    // Try to look up the item in the calendar DB first
    let item_owner = match state.storage.get_item_owner(&item_id).await {
        Ok(Some(o)) => Some(o),
        Ok(None) => None,
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred");
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorInternalServerError",
                "An internal error occurred",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Contacts are gateway-mapped items keyed by a `contact-` ServerId and are
    // not present in the calendar item map; resolve them before the
    // "not in calendar DB → email" fallbacks below, which would otherwise
    // misroute every contact read to JMAP email.
    if item_id.starts_with("contact-")
        && (state.carddav_client.is_some() || state.jmap_client.is_some())
    {
        return handle_get_contact_item(state, auth, body).await;
    }

    // Fast path: if the item ID has the email prefix, route directly to JMAP
    if crate::email::is_email_server_id(&item_id) && state.email_available() {
        return handle_get_email_item(state, auth, &item_id, include_mime).await;
    }

    // If item not found in calendar DB and email is enabled, try JMAP
    if item_owner.is_none() && state.cfg.email_enabled && state.jmap_client.is_some() {
        return handle_get_email_item(state, auth, &item_id, include_mime).await;
    }

    // If explicitly requesting email type, route to JMAP
    if is_email_request && state.cfg.email_enabled && state.jmap_client.is_some() {
        return handle_get_email_item(state, auth, &item_id, include_mime).await;
    }

    let item_owner = match item_owner {
        Some(o) => o,
        None => {
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorItemNotFound",
                "Requested item does not exist",
                StatusCode::OK,
            );
        }
    };
    let calendar_folder_id = folder_id_for(&item_owner, DistinguishedFolder::Calendar);
    let enforcement = PermissionEnforcement::new(&state.storage);
    let perm_ctx = PermissionContext::new(
        auth.username.clone(),
        item_owner.clone(),
        calendar_folder_id.clone(),
    );
    match enforcement.can_read_item(&perm_ctx).await {
        Ok(true) => {}
        Ok(false) => {
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorAccessDenied",
                "You do not have permission to read this calendar",
                StatusCode::FORBIDDEN,
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred during permission check");
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorInternalServerError",
                "An internal error occurred during permission check",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    }

    let item = match state
        .storage
        .get_ews_item_by_server_id(&item_owner, &item_id)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred while loading the item");
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorInternalServerError",
                "An internal error occurred while loading the item",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let Some(item) = item else {
        return operation_error_response(
            &EwsAction::GetItem,
            "ErrorItemNotFound",
            "Requested item does not exist",
            StatusCode::OK,
        );
    };
    let ck = changekey_for_item(&item);
    let shape = requested_item_shape(body);

    // Choose backend: JMAP if resource_href indicates jmap://, else CalDAV
    let calendar_item_xml = if item.resource_href.starts_with("jmap://") {
        // Parse resource_href: jmap://calendar/{account_id}/{event_id}
        let parts: Vec<&str> = item
            .resource_href
            .trim_start_matches("jmap://calendar/")
            .split('/')
            .collect();
        if parts.len() != 2 {
            tracing::warn!(resource_href = %item.resource_href, "Invalid JMAP resource href");
            return operation_error_response(
                &EwsAction::GetItem,
                "ErrorInvalidIdMalformed",
                "Invalid calendar item ID",
                StatusCode::OK,
            );
        }
        let account_id = parts[0];
        let event_id = parts[1];
        let password_secret = SecretString::from(auth.password.expose_secret());
        let jmap = match &state.jmap_client {
            Some(j) => j,
            None => {
                tracing::error!("JMAP client not available for JMAP calendar item");
                return operation_error_response(
                    &EwsAction::GetItem,
                    "ErrorInternalServerError",
                    "JMAP backend not configured",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
        match jmap
            .get_calendar_event(account_id, event_id, &item_owner, &password_secret)
            .await
        {
            Ok((ics, _returned_event_id, _etag)) => match parse_ics_event(&ics) {
                Some(ci) => {
                    let att_list = state
                        .attachment_manager
                        .get_attachments_for_item(&item_owner, &item.server_id)
                        .await
                        .unwrap_or_default();
                    let has_atts = !att_list.is_empty();
                    let att_summaries: Vec<_> =
                        att_list.iter().map(|a| a.to_ews_summary()).collect();
                    let att_ref = if att_summaries.is_empty() {
                        None
                    } else {
                        Some(att_summaries.as_slice())
                    };
                    render_ews_calendar_item_xml_with_shape(
                        &item.server_id,
                        &ck,
                        &ci,
                        shape,
                        has_atts,
                        att_ref,
                    )
                }
                None => format!(
                    r#"<t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:UID>{}</t:UID></t:CalendarItem>"#,
                    xml_escape(&item.server_id),
                    xml_escape(&ck),
                    xml_escape(item.uid.as_deref().unwrap_or(&item.server_id)),
                    xml_escape(item.uid.as_deref().unwrap_or(&item.server_id))
                ),
            },
            Err(e) => {
                tracing::warn!(error = %e, "JMAP get_calendar_event failed, falling back to CalDAV if possible");
                // Fallback to CalDAV if possible
                let caldav = match state.caldav() {
                    Ok(c) => c,
                    Err(e2) => {
                        tracing::error!(error = %e2, "CalDAV client unavailable for fallback");
                        return operation_error_response(
                            &EwsAction::GetItem,
                            "ErrorInternalServerError",
                            "An internal error occurred",
                            StatusCode::INTERNAL_SERVER_ERROR,
                        );
                    }
                };
                match caldav
                    .get_event(
                        &item.resource_href,
                        &item_owner,
                        auth.password.expose_secret(),
                    )
                    .await
                {
                    Ok((ics, _)) => match parse_ics_event(&ics) {
                        Some(ci) => {
                            let att_list = state
                                .attachment_manager
                                .get_attachments_for_item(&item_owner, &item.server_id)
                                .await
                                .unwrap_or_default();
                            let has_atts = !att_list.is_empty();
                            let att_summaries: Vec<_> =
                                att_list.iter().map(|a| a.to_ews_summary()).collect();
                            let att_ref = if att_summaries.is_empty() {
                                None
                            } else {
                                Some(att_summaries.as_slice())
                            };
                            render_ews_calendar_item_xml_with_shape(
                                &item.server_id,
                                &ck,
                                &ci,
                                shape,
                                has_atts,
                                att_ref,
                            )
                        }
                        None => format!(
                            r#"<t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:UID>{}</t:UID></t:CalendarItem>"#,
                            xml_escape(&item.server_id),
                            xml_escape(&ck),
                            xml_escape(item.uid.as_deref().unwrap_or(&item.server_id)),
                            xml_escape(item.uid.as_deref().unwrap_or(&item.server_id))
                        ),
                    },
                    Err(_) => format!(
                        r#"<t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:UID>{}</t:UID></t:CalendarItem>"#,
                        xml_escape(&item.server_id),
                        xml_escape(&ck),
                        xml_escape(item.uid.as_deref().unwrap_or(&item.server_id)),
                        xml_escape(item.uid.as_deref().unwrap_or(&item.server_id))
                    ),
                }
            }
        }
    } else {
        let caldav = match state.caldav() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "An internal error occurred");
                return operation_error_response(
                    &EwsAction::GetItem,
                    "ErrorInternalServerError",
                    "An internal error occurred",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
        match caldav
            .get_event(
                &item.resource_href,
                &item_owner,
                auth.password.expose_secret(),
            )
            .await
        {
            Ok((ics, _)) => match parse_ics_event(&ics) {
                Some(ci) => {
                    let att_list = state
                        .attachment_manager
                        .get_attachments_for_item(&item_owner, &item.server_id)
                        .await
                        .unwrap_or_default();
                    let has_atts = !att_list.is_empty();
                    let att_summaries: Vec<_> =
                        att_list.iter().map(|a| a.to_ews_summary()).collect();
                    let att_ref = if att_summaries.is_empty() {
                        None
                    } else {
                        Some(att_summaries.as_slice())
                    };
                    render_ews_calendar_item_xml_with_shape(
                        &item.server_id,
                        &ck,
                        &ci,
                        shape,
                        has_atts,
                        att_ref,
                    )
                }
                None => format!(
                    r#"<t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:UID>{}</t:UID></t:CalendarItem>"#,
                    xml_escape(&item.server_id),
                    xml_escape(&ck),
                    xml_escape(item.uid.as_deref().unwrap_or(&item.server_id)),
                    xml_escape(item.uid.as_deref().unwrap_or(&item.server_id))
                ),
            },
            Err(_) => format!(
                r#"<t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /><t:Subject>{}</t:Subject><t:UID>{}</t:UID></t:CalendarItem>"#,
                xml_escape(&item.server_id),
                xml_escape(&ck),
                xml_escape(item.uid.as_deref().unwrap_or(&item.server_id)),
                xml_escape(item.uid.as_deref().unwrap_or(&item.server_id))
            ),
        }
    };
    let response = format!(
        r#"<m:GetItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:GetItemResponseMessage></m:ResponseMessages></m:GetItemResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, calendar_item_xml
    );
    soap_ok(response)
}

fn encode_sync_state_cursor(last_seen_seq: i64, upper_bound_seq: i64) -> String {
    let payload = format!("seq:{}:{}", last_seen_seq.max(0), upper_bound_seq.max(0));
    STANDARD.encode(payload.as_bytes())
}

fn decode_sync_state_cursor(marker: &str) -> Result<(i64, i64), ()> {
    let raw = STANDARD.decode(marker).map_err(|_| ())?;
    let decoded = String::from_utf8(raw).map_err(|_| ())?;
    let rest = decoded.strip_prefix("seq:").ok_or(())?;
    let mut parts = rest.split(':');
    let last_seen = parts.next().ok_or(())?.parse::<i64>().map_err(|_| ())?;
    let upper_bound = parts.next().ok_or(())?.parse::<i64>().map_err(|_| ())?;
    if parts.next().is_some() {
        return Err(());
    }
    Ok((last_seen.max(0), upper_bound.max(last_seen)))
}

fn parse_sync_state_marker(marker: Option<String>) -> Result<(i64, i64), ()> {
    match marker {
        None => Ok((0, 0)),
        Some(m) if m.is_empty() || m == "0" => Ok((0, 0)),
        Some(m) => decode_sync_state_cursor(&m),
    }
}

/// Encode an in-progress EWS email prime page's continuation into the opaque
/// `SyncState` returned to the client. The token is SELF-DESCRIBING — it carries
/// the page's origin (absolute `position`, RFC 8620 §5.5 `anchor`, and the
/// prime's query state) — so a retry that echoes it re-delivers the SAME page
/// instead of skipping it, and two clients priming the same folder each carry
/// their own progress instead of sharing one server-side row. The fields are
/// individually base64-encoded so an opaque query state (which may contain `:`)
/// cannot be mistaken for a field separator.
fn encode_prime_continuation_token(
    position: u64,
    anchor: Option<&str>,
    query_state: &str,
) -> String {
    let anchor = STANDARD.encode(anchor.unwrap_or("").as_bytes());
    let state = STANDARD.encode(query_state.as_bytes());
    STANDARD.encode(format!("prime:{position}:{anchor}:{state}").as_bytes())
}

/// Decode a prime-continuation token produced by
/// [`encode_prime_continuation_token`]. `None` for anything else (a plain JMAP
/// query state, a `seq:` cursor, or malformed input), so the caller routes it
/// down the delta path.
fn decode_prime_continuation_token(marker: &str) -> Option<(u64, Option<String>, String)> {
    let raw = STANDARD.decode(marker).ok()?;
    let decoded = String::from_utf8(raw).ok()?;
    let rest = decoded.strip_prefix("prime:")?;
    let mut parts = rest.split(':');
    let position = parts.next()?.parse::<u64>().ok()?;
    let anchor = String::from_utf8(STANDARD.decode(parts.next()?).ok()?).ok()?;
    let query_state = String::from_utf8(STANDARD.decode(parts.next()?).ok()?).ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((
        position,
        if anchor.is_empty() {
            None
        } else {
            Some(anchor)
        },
        query_state,
    ))
}

/// Encode an EWS email DELTA's outgoing `SyncState`. The client's incoming token
/// is the cursor `Email/queryChanges` resumes from; when the backend reports no
/// membership change it returns the SAME `newQueryState` the client sent, so an
/// outgoing token equal to the incoming one would be cached under a token the
/// client has ALREADY received — and the replay branch (keyed on the incoming
/// cursor, `src/ews.rs`) would then answer every later request carrying that
/// token from the cache WITHOUT consulting the backend, so a subsequent arrival
/// or flag edit would never be delivered. Wrapping the backend state with a fresh
/// `nonce` guarantees the outgoing token differs from the token the response was
/// cached under, so the client's next request never matches the previous replay
/// entry and always recomputes; a genuinely lost response is still replayable
/// because the retry echoes the exact token it was cached under. The raw backend
/// query state is preserved (base64) for `Email/queryChanges`.
fn encode_delta_sync_state(base: &str, nonce: &str) -> String {
    let base = STANDARD.encode(base.as_bytes());
    let nonce = STANDARD.encode(nonce.as_bytes());
    STANDARD.encode(format!("edelta:{base}:{nonce}").as_bytes())
}

/// Decode an [`encode_delta_sync_state`] token into `(base_query_state, nonce)`.
/// `None` for any other shape (a bare JMAP query state from a prime, a
/// prime-continuation token, or malformed input), so the caller falls back to
/// treating the whole token as the raw cursor.
fn decode_delta_sync_state(token: &str) -> Option<(String, String)> {
    let raw = STANDARD.decode(token).ok()?;
    let decoded = String::from_utf8(raw).ok()?;
    let rest = decoded.strip_prefix("edelta:")?;
    let mut parts = rest.split(':');
    let base = String::from_utf8(STANDARD.decode(parts.next()?).ok()?).ok()?;
    let nonce = String::from_utf8(STANDARD.decode(parts.next()?).ok()?).ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((base, nonce))
}

/// Handle the EWS email initial sync (prime) and its continuation.
///
/// A null `SyncState` starts a fresh prime. A request that echoes a
/// prime-continuation token (see [`encode_prime_continuation_token`]) continues
/// that prime: the token is SELF-DESCRIBING, so the page it names is re-derived
/// from the token alone — a retry that echoes the token re-delivers the SAME
/// page (no cursor to advance ahead of the response), and two clients priming
/// the same folder each carry their own progress (no shared server row). The
/// continuation's `SyncState` is the prime's query state, so a quiet
/// `Email/queryChanges` from it still delivers everything the prime omitted.
#[allow(clippy::too_many_arguments)]
async fn handle_sync_email_prime(
    state: &Arc<AppState>,
    auth: &AuthContext,
    folder_id: &str,
    owner: &str,
    mailbox_role: &str,
    account_id: &str,
    max_changes: usize,
    fresh: bool,
    continuation: Option<(u64, Option<String>, String)>,
) -> Response {
    use crate::email::{email_server_id_from_jmap_id, render_jmap_email_as_ews_message};
    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "JMAP client not configured for email",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    // The prime either starts fresh (null SyncState) or continues the page named
    // by the client's prime-continuation token. The continuation state lives in
    // the token, not a server row, so a lost response is retried identically and
    // two clients never share progress.
    let is_fresh_prime = fresh;
    // A fresh prime restarts the stream: any cached delta replay keyed on an old
    // cursor is obsolete, so drop it. (A continuation leaves it in place.)
    if is_fresh_prime && let Err(e) = state.storage.clear_ews_delta_replay(owner, folder_id).await {
        // Fail closed, like the ledger clear below: a stale replay cache would
        // let the fresh prime replay ops from the abandoned stream.
        tracing::error!(folder_id = %folder_id, error = %e, "Failed to clear EWS delta replay on fresh prime");
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorServerBusy",
            "Failed to reset the delta replay cache",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    // A fresh prime also resets the delivered-membership ledger: the client is
    // told to forget the folder, so the rows recording what it holds must be
    // dropped before the prime re-records its delivered set. A row left from a
    // prior stream for an id no longer in the mailbox would otherwise make a
    // later re-arrival of that id look like an in-place `Update` (the overlap
    // decision reads this ledger) instead of a `Create`.
    if is_fresh_prime
        && let Err(e) = state
            .storage
            .clear_email_delivered_membership(owner, folder_id)
            .await
    {
        // Fail closed: acknowledging a prime whose stale ledger survived would
        // make a re-arriving id look like an in-place Update instead of a
        // Create. The client retries once storage recovers.
        tracing::error!(folder_id = %folder_id, error = %e, "Failed to clear EWS delivered-membership ledger on fresh prime");
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorServerBusy",
            "Failed to reset the delivered-membership ledger",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    let (start_position, anchor_id, mut query_state) = if is_fresh_prime {
        (0u64, None, String::new())
    } else {
        continuation.unwrap_or((0u64, None, String::new()))
    };

    // The flag baseline is captured ONCE, at the START of a fresh prime. A
    // continuation must NOT re-capture: doing so would fold a flag edit made
    // during pagination into the baseline as "already synchronized", so the
    // later delta would never report it. A capture failure fails the prime
    // closed (retryable).
    // The mailbox backing this folder, when it is known: the prime's renders
    // must prove membership against it (a message can leave the mailbox between
    // `Email/query` and `Email/get`).
    // The mailbox is resolved for EVERY prime page, not only the fresh one: a
    // continuation page renders its own `Create`s and must prove membership the
    // same way, or a message that left the mailbox mid-pagination is delivered
    // as a ghost the client can never refresh away.
    let mut prime_mailbox_id: Option<String> = None;
    if mailbox_role != "outbox" {
        match jmap
            .get_mailbox_ids_for_role(account_id, mailbox_role, &auth.username, &auth.password)
            .await
        {
            Ok(ids) => {
                if let Some(mailbox_id) = ids.into_iter().next() {
                    if is_fresh_prime
                        && let Err(e) = crate::eas::capture_email_keyword_baseline(
                            state,
                            jmap,
                            account_id,
                            &mailbox_id,
                            &auth.username,
                            &auth.password,
                            folder_id,
                        )
                        .await
                    {
                        tracing::error!(error = %e, "Failed to capture EWS email keyword baseline");
                        return operation_error_response(
                            &EwsAction::SyncFolderItems,
                            "ErrorServerBusy",
                            "Failed to establish the email flag baseline",
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                    }
                    prime_mailbox_id = Some(mailbox_id);
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "JMAP mailbox lookup failed capturing the EWS email flag baseline");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorServerBusy",
                    "Failed to resolve the mailbox for this folder",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }
        }
    }

    // Initial sync: JMAP queryChanges requires a valid sinceQueryState
    // token. Use Email/query + Email/get (batched) to fetch current emails
    // and capture the query's state token for subsequent deltas.
    let mut result = match crate::email::fetch_emails_jmap(
        state,
        &crate::email::FetchEmailsParams {
            account_id,
            mailbox_role,
            position: start_position,
            limit: max_changes as u64,
            username: &auth.username,
            password: &auth.password,
            search_filter: None,
            mailbox_id: None,
            anchor: anchor_id.as_deref(),
            anchor_offset: 1,
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "JMAP Email/query failed for initial sync");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "Failed to fetch emails for initial sync",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    // The anchor is gone (the message was destroyed mid-prime). Restart the page
    // from the HEAD (position 0, no anchor): the stored `start_position` is the
    // index PAST the previous window, and when the anchor is deleted it is NOT
    // safe to resume there (or at `start_position - 1`) — more than the anchor
    // may have been deleted above the stored offset, so a numeric resume can
    // skip an undelivered message, and that message is already inside the
    // prime's query state so no later delta would re-report it. Re-delivering
    // the prefix is safe: EWS clients deduplicate Creates by ItemId.
    if result.anchor_not_found {
        result = match crate::email::fetch_emails_jmap(
            state,
            &crate::email::FetchEmailsParams {
                account_id,
                mailbox_role,
                position: 0,
                limit: max_changes as u64,
                username: &auth.username,
                password: &auth.password,
                search_filter: None,
                mailbox_id: None,
                anchor: None,
                anchor_offset: 0,
            },
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "JMAP Email/query failed for initial sync (head restart)");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInternalServerError",
                    "Failed to fetch emails for initial sync",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
    }

    let emails = result.emails;
    // The delta drives `Email/queryChanges`, which resumes from a `queryState`,
    // so the opaque `SyncState` stored here must be the query's state — not the
    // `Email/get` data-type state. A fresh prime captures it now; a continuation
    // REUSES the state captured at the prime's start, so a quiet
    // `Email/queryChanges` from it still delivers everything the snapshot
    // omitted (committing a per-page token here would silently drop every
    // message the prime never delivered). An empty state (a transient Stalwart
    // error, an unrecognised role, or an empty mailbox lookup) must NOT be
    // stored as a successful empty folder: the client would treat the next
    // request as another initial sync. Report a retryable server error instead.
    // The Outbox has no JMAP mailbox and legitimately yields an empty state.
    if query_state.is_empty() {
        query_state = result.query_state.clone();
    }
    if query_state.is_empty() && mailbox_role != "outbox" {
        tracing::error!(
            folder_id = %folder_id,
            mailbox_role,
            "JMAP initial email sync produced no query state; reporting server busy"
        );
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorServerBusy",
            "Failed to establish an email sync state",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }

    let mut changes_xml = String::new();
    for email in &emails {
        // A message that left the mailbox between the query and the get is a
        // GHOST: it is inside the prime's query state, so no later delta will
        // ever report its departure and the client would keep an item that
        // cannot be opened, updated or deleted. The query is the membership
        // source, `Email/get` the current truth — deliver only messages the
        // mailbox still holds.
        if let Some(mailbox_id) = prime_mailbox_id.as_deref()
            && !email
                .mailbox_ids
                .as_ref()
                .is_some_and(|m| m.contains_key(mailbox_id))
        {
            tracing::debug!(
                email_id = %email.id.as_deref().unwrap_or("unknown"),
                mailbox_id,
                "EWS prime skipped a message that left the mailbox mid-snapshot"
            );
            continue;
        }
        let jmap_id = email.id.as_deref().unwrap_or("unknown");
        let server_id = email_server_id_from_jmap_id(jmap_id);
        let change_key = server_id.clone();
        // Seed the flag baseline for the delivered message (same behavior as the
        // EAS delta's `render_pending_email_op`): a message that arrived during
        // pagination is absent from the baseline captured at the start of the
        // prime, and the bounded rotating scan records a first observation
        // WITHOUT a change, so a flag edit made before the scan reaches the
        // message would be silently dropped. Recording the delivered keywords
        // makes the next scan report any change from the client-visible state. A
        // failed write fails the prime closed (retryable); the upsert is
        // idempotent, so a retry re-seeds cleanly.
        if let Err(e) = state
            .storage
            .upsert_email_keyword(owner, folder_id, jmap_id, &email.sorted_active_keywords())
            .await
        {
            tracing::error!(error = %e, email_id = %jmap_id, "Failed to seed EWS prime email keyword baseline");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorServerBusy",
                "Failed to record the delivered email's flag baseline",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
        let _ = write!(
            changes_xml,
            r#"<t:Create>{}</t:Create>"#,
            render_jmap_email_as_ews_message(email, &server_id, &change_key)
        );
        // Record DELIVERED membership for the prime's Create so the next delta's
        // overlap decision classifies a later added+removed for this id as a held
        // `Update`, not a duplicate `Create`. Written here (not only at the delta)
        // because the prime is where the client first receives the item; a
        // failure fails the prime closed (retryable), matching the baseline seed.
        if let Err(e) = state
            .storage
            .record_email_delivered_membership(owner, folder_id, jmap_id)
            .await
        {
            tracing::error!(error = %e, email_id = %jmap_id, "Failed to record delivered EWS prime membership");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorServerBusy",
                "Failed to record the delivered email's membership",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    }

    // Whether this window drained the snapshot. A clipped window (a full
    // `max_changes` page) reports `IncludesLastItemInRange=false` and hands back
    // a self-describing continuation token; the client's follow-up Sync echoes
    // it to resume. The SyncState is the prime's query state either way, so a
    // quiet `Email/queryChanges` still delivers whatever the prime omitted.
    //
    // Drain is decided from RFC 8620 §5.5's authoritative response `position`
    // and `total`, NOT from a short page: the server MAY apply a lower `limit`
    // than requested, so `emails.len() < max_changes` does NOT mean the set is
    // exhausted — a short page would falsely report `IncludesLastItemInRange=
    // true`, silently dropping every later message.
    // `query_position` is the absolute index of the first returned id; the page
    // is drained when it reaches `total`.
    let snapshot_drained =
        result.query_position.saturating_add(emails.len() as u64) >= result.total;
    // The token the client echoes to continue. On a clipped window it carries
    // the NEXT page's origin — the RFC 8620 §5.5 absolute index past the
    // delivered page (`query_position + delivered`, NOT `start_position +
    // delivered`: after a head restart the page began at 0) and the last
    // delivered id as the anchor — together with the prime's query state. On a
    // drained window it is just the query state, so the next request takes the
    // delta path. The token is self-describing, so a lost response is retried
    // with the identical token and re-delivers the same page.
    let sync_state = if snapshot_drained {
        query_state.clone()
    } else {
        let next_position = result.query_position + emails.len() as u64;
        encode_prime_continuation_token(
            next_position,
            result.query_last_id.as_deref(),
            &query_state,
        )
    };

    if let Err(e) = state
        .storage
        .set_ews_sync_state(owner, folder_id, &query_state)
        .await
    {
        tracing::warn!(folder_id = %folder_id, error = %e, "Failed to set EWS email sync state");
    }

    let includes_last = if snapshot_drained { "true" } else { "false" };
    let response = format!(
        r#"<m:SyncFolderItemsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SyncFolderItemsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SyncState>{}</m:SyncState><m:IncludesLastItemInRange>{}</m:IncludesLastItemInRange><m:Changes>{}</m:Changes></m:SyncFolderItemsResponseMessage></m:ResponseMessages></m:SyncFolderItemsResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&sync_state),
        includes_last,
        changes_xml
    );
    soap_ok(response)
}

/// Does the fetched message STILL belong to `mailbox_id`?
///
/// The membership feed reports the ids whose `mailboxIds` changed, so an id can
/// be in `added` while the message has already moved on again: rendering a
/// Create/Update from such a fetch would place the item in two folders at once.
/// A missing `mailboxIds` property is treated as a member (never filter mail on
/// an absent property — `mailboxIds` is always requested, so this is a server
/// quirk, and dropping a genuine arrival would lose it).
fn email_lives_in_mailbox(email: &crate::jmap::JmapEmail, mailbox_id: &str) -> bool {
    match email.mailbox_ids.as_ref() {
        Some(map) => map.get(mailbox_id).copied().unwrap_or(false),
        None => true,
    }
}

/// De-duplicate ids while preserving first-occurrence order.
///
/// A `queryChanges` result may list an id in both `created` and `destroyed`
/// (an in-place move) and, in principle, twice in one list. The batched fetch
/// wants each id once; the render loops still walk the ORIGINAL list so their
/// output order is untouched.
fn unique_ids(ids: &[String]) -> Vec<String> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.as_str()) {
            out.push(id.clone());
        }
    }
    out
}

/// Fetch one phase's messages in a single batched `Email/get` and index the
/// result by `Email.id`.
///
/// `Email/get` makes no ordering promise (RFC 8621 §4.1), so the caller must
/// look each id up in the map rather than index the response by position.
/// `get_emails` chunks the id list at the session's `maxObjectsInGet`, so a
/// `MaxChangesReturned`-bounded delta costs at most two requests. The property
/// list is [`JmapClient::MAIL_PROPERTIES`] — exactly what
/// [`JmapClient::get_email`] requests — so the rendered `<t:Message>` is
/// byte-identical to the per-id version.
async fn fetch_emails_by_id(
    jmap: &JmapClient,
    account_id: &str,
    ids: &[String],
    username: &str,
    password: &secrecy::SecretString,
) -> anyhow::Result<std::collections::HashMap<String, crate::jmap::JmapEmail>> {
    let mut by_id = std::collections::HashMap::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(by_id);
    }
    let properties = serde_json::json!(JmapClient::MAIL_PROPERTIES);
    for email in jmap
        .get_emails(account_id, ids, Some(properties), username, password, true)
        .await?
    {
        match email.id.clone() {
            Some(id) => {
                by_id.insert(id, email);
            }
            // `id` is a core `Email/get` property; a row without it cannot be
            // attributed to a requested id, so it is treated as absent.
            None => tracing::debug!(
                target: "ews",
                "JMAP Email/get returned a message without an id; ignoring it"
            ),
        }
    }
    Ok(by_id)
}

async fn handle_sync_email_folder_items(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
    folder: &DistinguishedFolder,
) -> Response {
    use crate::email::{email_server_id_from_jmap_id, render_jmap_email_as_ews_message};

    let owner = owner_from_username(&auth.username);
    let folder_id = folder_id_for(owner, *folder);
    let max_changes = extract_int(body, b"MaxChangesReturned", 100).clamp(1, 512);

    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "JMAP client not configured for email",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "JMAP get_account_id failed in SyncFolderItems");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorServerBusy",
                "JMAP account lookup failed; retry later",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };

    // Retrieve the current sync state (JMAP state token) from our DB. A null
    // (or empty) SyncState starts a fresh prime.
    let requested_state = extract_first_tag_text(body, b"SyncState");
    let old_state_token = requested_state.unwrap_or_default();
    let is_initial = old_state_token.is_empty();
    // A prime CONTINUATION is signalled by the self-describing token the prime
    // returned (`encode_prime_continuation_token`): it names the next page's
    // origin, so the page is re-derived from the token alone — a retry that
    // echoes it re-delivers the SAME page and two clients never share progress.
    // Any other non-empty state (a plain JMAP query state) is the delta cursor.
    let continuation = decode_prime_continuation_token(&old_state_token);
    // A delta's outgoing `SyncState` is a wrapper carrying the backend query
    // state plus a per-response nonce (`encode_delta_sync_state`). Unwrap it to
    // recover the raw cursor `Email/queryChanges` resumes from; a bare state
    // (from a prime that drained) or a prime-continuation token is used verbatim.
    let delta_cursor = decode_delta_sync_state(&old_state_token)
        .map(|(base, _)| base)
        .unwrap_or_else(|| old_state_token.clone());

    // Map EWS distinguished folder to JMAP mailbox role
    let mailbox_role = match folder {
        DistinguishedFolder::Inbox => "inbox",
        DistinguishedFolder::SentItems => "sent",
        DistinguishedFolder::Drafts => "drafts",
        DistinguishedFolder::JunkEmail => "junk",
        DistinguishedFolder::DeletedItems => "trash",
        DistinguishedFolder::Outbox => "outbox",
        // MsgFolderRoot is the email root — not a specific mailbox.
        // Returning "inbox" here is a safe fallback since the client
        // is syncing the top-level email folder.
        DistinguishedFolder::MsgFolderRoot => "inbox",
        _ => {
            tracing::warn!(
                ?folder,
                "Unrecognised EWS folder for email SyncFolderItems; returning empty"
            );
            "outbox" // fetch_emails_jmap returns empty for outbox
        }
    };

    if is_initial || continuation.is_some() {
        return handle_sync_email_prime(
            state,
            auth,
            &folder_id,
            owner,
            mailbox_role,
            &account_id,
            max_changes,
            is_initial,
            continuation,
        )
        .await;
    }

    // Serialize the whole delta for this (owner, folder) from the replay-cache
    // lookup through the replay-cache write. Two concurrent requests carrying
    // the SAME incoming cursor would otherwise both miss the replay cache, both
    // run the keyword scan, and the second would overwrite the first's cached
    // response — if the first response was lost, its flag-only `<t:Update>` would
    // never be delivered (the advanced baseline suppresses the diff, and the
    // membership feed reports nothing). The guard is acquired AFTER the prime
    // branch above (a prime writes no replay) and released on every early return
    // (RAII), so a request that returns without writing never holds it.
    let delta_lock = state
        .ews_delta_locks
        .entry(format!("{owner}:{folder_id}"))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _delta_guard = delta_lock.lock().await;

    // Replay a cached response for this EXACT incoming cursor. The delta's
    // in-place flag `<t:Update>`s come from a rotating keyword scan whose
    // baseline is advanced when the response is built; if the HTTP response was
    // lost, the client retries with the same incoming `SyncState`, the
    // membership feed is quiet and the scan is clean — the flag update would be
    // lost forever. Returning the identical cached `<Changes>` keeps it
    // deliverable. The cache is keyed on the incoming cursor, so a client that
    // has moved on (a different cursor) never sees a stale replay.
    match state
        .storage
        .get_ews_delta_replay(owner, &folder_id, &old_state_token)
        .await
    {
        Ok(Some((new_state, changes_xml, includes_last))) => {
            let includes_last = if includes_last { "true" } else { "false" };
            let response = format!(
                r#"<m:SyncFolderItemsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SyncFolderItemsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SyncState>{}</m:SyncState><m:IncludesLastItemInRange>{}</m:IncludesLastItemInRange><m:Changes>{}</m:Changes></m:SyncFolderItemsResponseMessage></m:ResponseMessages></m:SyncFolderItemsResponse>"#,
                EWS_MSG_NS,
                EWS_TYPE_NS,
                xml_escape(&new_state),
                includes_last,
                changes_xml
            );
            return soap_ok(response);
        }
        Ok(None) => {}
        Err(e) => {
            tracing::error!(error = %e, folder_id = %folder_id, "Failed to read the EWS email delta replay cache");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "Failed to read the email sync replay cache",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    }

    // Resolve the concrete JMAP mailbox id backing this EWS folder, for the
    // mailbox-scoped `Email/queryChanges` delta feed. The account-wide
    // `Email/changes` would leak every other folder's mail into this folder.
    // A backend/transport failure must NOT be collapsed into "no mailbox" (that
    // would answer ErrorFolderNotFound, which a client may treat as a
    // permanent, non-retryable condition); only a successful empty lookup is a
    // missing folder.
    let resolved_mailbox_id: Option<String> = match jmap
        .get_mailbox_ids_for_role(&account_id, mailbox_role, &auth.username, &auth.password)
        .await
    {
        Ok(ids) => ids.into_iter().next(),
        Err(e) => {
            tracing::error!(error = %e, "JMAP mailbox lookup failed for EWS email delta");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorServerBusy",
                "Failed to resolve the mailbox for this folder",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };

    // Subsequent sync: drive the mailbox-scoped `Email/queryChanges` feed with
    // the stored query state. `Email/changes` is account-wide and would leak
    // every other folder's mail into this folder's sync. `maxChanges` bounds
    // each page; a page that still advanced the state without reporting
    // anything (the server clipped it) keeps `IncludesLastItemInRange` false so
    // the client re-syncs from the returned state to drain the remainder.
    let Some(mailbox_id) = resolved_mailbox_id.clone() else {
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorFolderNotFound",
            "No mailbox backing this email folder",
            StatusCode::OK,
        );
    };

    let changes_result = jmap
        .query_email_changes(
            &account_id,
            &mailbox_id,
            &delta_cursor,
            &auth.username,
            &auth.password,
            Some(max_changes as u32),
        )
        .await;

    let changes = match changes_result {
        Ok(r) => r,
        Err(e) => {
            // The stored state is no longer valid on the backend: force the
            // client to re-prime with a null SyncState.
            if e.downcast_ref::<crate::jmap::CannotCalculateChanges>()
                .is_some()
            {
                tracing::info!(error = %e, "EWS email delta state invalid; forcing re-prime");
                // The cached replay (if any) belongs to a cursor the backend can
                // no longer compute; drop it so it cannot shadow the forced
                // re-prime.
                if let Err(e) = state
                    .storage
                    .clear_ews_delta_replay(owner, &folder_id)
                    .await
                {
                    tracing::warn!(folder_id = %folder_id, error = %e, "Failed to clear the EWS email delta replay cache");
                }
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInvalidSyncStateData",
                    "Sync state is no longer valid; re-sync from a null SyncState",
                    StatusCode::OK,
                );
            }
            tracing::error!(error = %e, "JMAP Email/queryChanges failed");
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "Failed to sync email changes via JMAP",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // An id present in BOTH lists is an in-place move within the mailbox
    // (Stalwart reports a reorder as added+removed); render it as an Update
    // below, NOT as a Create (a client would reject a Create for an item it
    // already holds). `overlap` is the INTERSECTION of the two lists, so the
    // membership-op budget below counts a moved id once and the departed-id
    // set (used to prune the keyword baseline) still excludes it.
    let created_set: std::collections::HashSet<&str> =
        changes.created.iter().map(String::as_str).collect();
    let overlap_all: std::collections::HashSet<&str> = changes
        .destroyed
        .iter()
        .map(String::as_str)
        .filter(|id| created_set.contains(id))
        .collect();
    // An id in BOTH `added` and `removed` is ambiguous: `Email/queryChanges`
    // (RFC 8620 §5.6) requires it whenever a mutable filter property changed, so
    // it is EITHER a message the folder already holds whose flags re-sorted it
    // (a reorder → `Update`) OR a message NEWLY arriving in this mailbox that
    // the membership change moved it into (its `mailboxIds` — the `inMailbox`
    // filter property — changed, so it appears in both lists; the client has
    // never seen it here → `Create`). Decide from DELIVERED membership: the
    // delivered-membership ledger holds a row only for a message this folder
    // actually delivered to the client (a Create), so its presence means the
    // client already holds the item (Update) and its absence means the item is
    // new to the folder (Create). The keyword baseline is NOT a valid proxy: the
    // bounded scan records a baseline row for a message it merely OBSERVED (a
    // first observation, no `<Change>`), and a full baseline capture records
    // rows for the whole mailbox — either would misclassify a never-delivered
    // arrival as held. A storage READ failure fails the whole call closed
    // (retryable): guessing either way would either drop a genuinely new message
    // (rendered as an Update for an unknown item) or duplicate a held one.
    // Classify EVERY `created` id against the delivered-membership ledger in one
    // pass. An `overlap_all` id (also in `destroyed`) is a held `Update` when the
    // client already received it and a `Create` otherwise. A plain `created` id
    // the client already holds is a message the prime delivered but the first
    // delta lists again — the prime returns the query state captured BEFORE the
    // message arrived — so it must NOT be re-sent as a duplicate Create.
    let mut overlap_held: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut delivered_created: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for id in &changes.created {
        match state
            .storage
            .has_email_delivered_membership(owner, &folder_id, id)
            .await
        {
            Ok(true) => {
                delivered_created.insert(id.as_str());
                if overlap_all.contains(id.as_str()) {
                    overlap_held.insert(id.as_str());
                }
            }
            Ok(false) => {}
            Err(e) => {
                tracing::error!(
                    error = %e,
                    email_id = %id,
                    "Failed to read the delivered-membership ledger to classify a changed id; failing closed"
                );
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInternalServerError",
                    "Failed to classify a changed message",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }
    // The overlap ids the client ALREADY holds in this folder (reorder → Update
    // below); the rest are new arrivals (Create) and must NOT be skipped by the
    // created loop.

    // The EAS `Sync` delta recovers in-place flag edits with a bounded
    // per-collection keyword scan, because `Email/queryChanges` reports only
    // membership: a message that stays in this mailbox but gains/loses a
    // keyword (read, flagged, …) never appears in its `added`/`removed` lists.
    // The EWS delta drives the SAME membership-only feed, so it runs the SAME
    // scan — otherwise a flag edit made elsewhere (e.g. an EAS client on the
    // same mailbox) would never reach an EWS client, the gap the account-wide
    // `Email/changes` feed did not have. The scan is bounded per delta and
    // resumes from the same rotating position; its baseline rows + position are
    // persisted only AFTER the new state is committed below, so a crash cannot
    // advance the baseline past updates the client never received. Ids the
    // membership feed already carries this round are excluded from the emitted
    // `<Change>` set so a flag edit on a just-created/moved message is not
    // double-reported; the ids that LEFT this mailbox (not merely re-sorted in
    // place) seed the scan's prune list so their baseline rows are dropped.
    let membership_ids: std::collections::HashSet<String> = changes
        .created
        .iter()
        .chain(changes.destroyed.iter())
        .cloned()
        .collect();
    let mut flag_ops: Vec<crate::eas::PendingEmailOp> = changes
        .destroyed
        .iter()
        .filter(|id| !overlap_all.contains(id.as_str()))
        .map(|id| crate::eas::PendingEmailOp::delete(id.clone()))
        .collect();
    // `MaxChangesReturned` bounds the whole `<Changes>` list, not just the
    // membership feed. The membership ops this response will render are every
    // `created` id (as Create or, when it also left, an overlap Update) plus
    // every `destroyed` id that is not an overlap (as Delete); every overlap id
    // renders exactly once (Create in the created loop for a new arrival, Update
    // in the destroyed walk for a held reorder). The flag scan may therefore emit
    // only the remaining budget, so a bulk flag change (e.g. mark-all-read) is
    // capped exactly as a bulk membership change is. The excess is deferred: the
    // scan holds its rotating position so a later delta re-emits it, which is
    // the EWS analogue of the EAS overflow queue.
    let overlap_count = changes
        .destroyed
        .iter()
        .filter(|id| overlap_all.contains(id.as_str()))
        .count();
    let membership_ops = changes.created.len() + changes.destroyed.len() - overlap_count;
    let flag_budget = max_changes.saturating_sub(membership_ops);
    let keyword_scan = crate::eas::scan_email_keyword_changes(
        &crate::eas::KeywordScanCtx {
            state,
            jmap,
            account_id: &account_id,
            mailbox_id: &mailbox_id,
            username: &auth.username,
            password: &auth.password,
            state_collection_id: &folder_id,
        },
        &membership_ids,
        &mut flag_ops,
        Some(flag_budget),
    )
    .await;

    let mut changes_xml = String::new();

    // Render an arrival (newly in this mailbox) as a Create. A transient
    // `Email/get` failure must NOT be swallowed: storing `new_state` below
    // would make the delta skip this id permanently, because
    // `Email/queryChanges` never offers it again. Fail the whole call closed
    // (retryable) so the client retries from the same `SyncState`. A genuinely
    // vanished id (`Ok(None)`) is skipped instead: a later delta reports its
    // destruction, and re-adding a vanished id is a client-side error.
    let mut seeded_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Delivered Create/Update flag-baseline seeds, STAGED here and written only
    // after the whole response is built and its state committed (below). Writing
    // them inline would persist membership for a message whose Create the client
    // may never receive (a later `Email/get` failure fails the call closed) — on
    // the retry `has_email_delivered_membership` would then classify it as held
    // and emit an `Update` for an item the client never got.
    let mut pending_seeds: Vec<(String, Vec<String>)> = Vec::new();
    let mut rendered_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Ids whose delivered op rendered NO command (the message vanished between
    // the membership feed and the fetch). The client never receives them, so the
    // flag scan must not record a baseline row — a later edit would then emit an
    // `<t:Update>` for an item the client does not hold.
    let mut undelivered_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    // One batched `Email/get` per phase (Performance.md C1). Each phase used to
    // fetch its messages one id at a time, so a 512-item delta cost up to 512
    // sequential round trips; the batch costs at most two (`get_emails` chunks
    // the id list at the session's `maxObjectsInGet`). The per-id DECISION logic
    // below is unchanged and still runs in the original id order, so the emitted
    // `<t:Create>`/`<t:Update>`/`<t:Delete>` sequence — which `MaxChangesReturned`
    // truncates as a prefix — is byte-identical to the per-id version.
    let created_ids = unique_ids(&changes.created);
    let fetched_created = match fetch_emails_by_id(
        jmap,
        &account_id,
        &created_ids,
        &auth.username,
        &auth.password,
    )
    .await
    {
        Ok(map) => map,
        Err(e) => {
            tracing::error!(
                error = %e,
                count = created_ids.len(),
                "JMAP Email/get failed rendering EWS email Create/Update changes; failing closed"
            );
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "Failed to fetch a changed message",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    for email_id in &changes.created {
        // The client ALREADY holds this message in this folder (the prime or an
        // earlier delta delivered it) → re-send it as an Update, never a second
        // Create. That keeps a flag edit made since delivery reportable even when
        // the bounded scan has not reached the message yet. An id may appear in
        // both lists, so a held id already rendered is skipped.
        let is_update = delivered_created.contains(email_id.as_str());
        if is_update && rendered_ids.contains(email_id) {
            continue;
        }
        match fetched_created.get(email_id) {
            Some(email) if !email_lives_in_mailbox(email, &mailbox_id) => {
                // The message left this folder between the membership feed and
                // this fetch: a command here would describe an item that no
                // longer belongs to it (its departure is reported by the
                // destroyed walk as a Delete).
                undelivered_ids.insert(email_id.clone());
            }
            Some(email) => {
                let server_id = email_server_id_from_jmap_id(email_id);
                let change_key = server_id.clone();
                let tag = if is_update { "Update" } else { "Create" };
                let _ = write!(
                    changes_xml,
                    "<t:{tag}>{}</t:{tag}>",
                    render_jmap_email_as_ews_message(email, &server_id, &change_key)
                );
                rendered_ids.insert(email_id.clone());
                // Stage the flag baseline for a delivered Create/Update, exactly
                // as the EAS delta seeds a delivered `<Add>`: the bounded scan may
                // not reach this message before its flags change, and a missing
                // baseline row would record the new keywords as a first
                // observation (no `<Change>`) instead of reporting the edit.
                let keywords = email.sorted_active_keywords();
                pending_seeds.push((email_id.clone(), keywords));
                seeded_ids.insert(email_id.clone());
            }
            // Not in the response: the message vanished between the membership
            // feed and this fetch. A later delta reports its destruction, so it
            // must not get a baseline row.
            None => {
                undelivered_ids.insert(email_id.clone());
            }
        }
    }

    // Render a departure (left this mailbox) as a Delete. An id ALSO in the
    // created list is ambiguous: it is a reorder of a message the folder already
    // holds (in-place Update, not a Delete) OR a new arrival (already rendered as
    // a Create above, so it must be skipped here to avoid a spurious Delete).
    // `overlap_held` is exactly the held-in-folder subset; every other overlap id
    // was handled by the created loop. An overlap id whose LIVE membership says
    // the message left the folder is a genuine departure (Delete + membership
    // prune), not a reorder.
    //
    // Only those held overlap ids need a fetch (Delete vs Update); the remaining
    // departures render a Delete without one. Batched here for the same reason as
    // the created phase.
    let overlap_fetch_ids = unique_ids(
        &changes
            .destroyed
            .iter()
            .filter(|id| overlap_all.contains(id.as_str()) && overlap_held.contains(id.as_str()))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let fetched_overlap = match fetch_emails_by_id(
        jmap,
        &account_id,
        &overlap_fetch_ids,
        &auth.username,
        &auth.password,
    )
    .await
    {
        Ok(map) => map,
        Err(e) => {
            tracing::error!(
                error = %e,
                count = overlap_fetch_ids.len(),
                "JMAP Email/get failed rendering an EWS email overlap Update; failing closed"
            );
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "Failed to fetch a changed message",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let mut left_ids: Vec<String> = Vec::new();
    for email_id in &changes.destroyed {
        let server_id = email_server_id_from_jmap_id(email_id);
        if overlap_all.contains(email_id.as_str()) {
            // A new arrival (not held) was already rendered as a Create above —
            // skip it here. A held reorder is an in-place Update.
            if !overlap_held.contains(email_id.as_str()) {
                continue;
            }
            if rendered_ids.contains(email_id) {
                continue;
            }
            match fetched_overlap.get(email_id) {
                Some(email) if !email_lives_in_mailbox(email, &mailbox_id) => {
                    rendered_ids.insert(email_id.clone());
                    let _ = write!(
                        changes_xml,
                        r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
                        xml_escape(&server_id)
                    );
                    left_ids.push(email_id.clone());
                }
                Some(email) => {
                    rendered_ids.insert(email_id.clone());
                    let change_key = server_id.clone();
                    let _ = write!(
                        changes_xml,
                        r#"<t:Update>{}</t:Update>"#,
                        render_jmap_email_as_ews_message(email, &server_id, &change_key)
                    );
                    // Stage this delivered Update's flag baseline too. An overlap
                    // id is queued, so the scan never emits an op for it — but the
                    // bounded scan may not even REACH it, and a missing baseline
                    // row would make a later sweep record the next keyword set as a
                    // first observation (no `<Change>`). The staged seed makes the
                    // delivered Update's flags the baseline once the response is
                    // acknowledged.
                    let keywords = email.sorted_active_keywords();
                    pending_seeds.push((email_id.clone(), keywords));
                    seeded_ids.insert(email_id.clone());
                }
                None => {
                    undelivered_ids.insert(email_id.clone());
                }
            }
        } else {
            let _ = write!(
                changes_xml,
                r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
                xml_escape(&server_id)
            );
        }
    }

    // Render the in-place flag edits the membership feed cannot report as
    // `<t:Update>` entries. A transient `Email/get` failure fails the whole call
    // closed (retryable) for the same reason the membership loop does: the
    // baseline/position are persisted only after the state commit below, so a
    // failed fetch that still advanced the state would drop the flag edit
    // forever. An id that genuinely vanished (`Ok(None)`) is skipped — a later
    // delta reports its destruction. Batched: `flag_ops` is bounded by the
    // remaining `MaxChangesReturned` budget, so this is at most two requests.
    let flag_fetch_ids = unique_ids(
        &flag_ops
            .iter()
            .filter(|op| !op.is_delete())
            .map(|op| op.id.clone())
            .collect::<Vec<_>>(),
    );
    let fetched_flags = match fetch_emails_by_id(
        jmap,
        &account_id,
        &flag_fetch_ids,
        &auth.username,
        &auth.password,
    )
    .await
    {
        Ok(map) => map,
        Err(e) => {
            tracing::error!(
                error = %e,
                count = flag_fetch_ids.len(),
                "JMAP Email/get failed rendering EWS email flag updates; failing closed"
            );
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInternalServerError",
                "Failed to fetch a changed message",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    for op in &flag_ops {
        if op.is_delete() {
            continue;
        }
        match fetched_flags.get(&op.id) {
            Some(email) if !email_lives_in_mailbox(email, &mailbox_id) => {
                // Left the folder since the scan observed it: the membership feed
                // reports the departure, so a flag Update here would be a stray.
                undelivered_ids.insert(op.id.clone());
            }
            Some(email) => {
                let server_id = email_server_id_from_jmap_id(&op.id);
                let change_key = server_id.clone();
                let _ = write!(
                    changes_xml,
                    r#"<t:Update>{}</t:Update>"#,
                    render_jmap_email_as_ews_message(email, &server_id, &change_key)
                );
            }
            None => {
                undelivered_ids.insert(op.id.clone());
            }
        }
    }

    // Store the new sync state AND the staged delivered-membership seeds in ONE
    // transaction. Fail CLOSED: the flag-scan baseline and rotating position
    // below MUST NOT advance past a window whose token was not durably stored,
    // and a staged seed must not land without the state it was delivered under.
    // The membership feed (`Email/queryChanges`) is membership-only, so a retry
    // from the old `SyncState` cannot rediscover a flag-only `<t:Update>` the
    // client already received — if the baseline advanced while the token did
    // not, that edit would be lost forever. A failure here is therefore answered
    // with a retryable error (carrying the incoming state, so the client retries
    // the same window) rather than a success whose cursor the gateway could not
    // persist.
    // The ids this response rendered as a `<t:Delete>` (a departure from the
    // mailbox, excluding the overlap reorders handled as Updates/Creates). Their
    // delivered-membership rows are pruned in the same transaction as the new
    // state: the client no longer holds them, so a later re-arrival must be a
    // `Create`, not an in-place `Update`.
    let mut departed_ids: Vec<String> = changes
        .destroyed
        .iter()
        .filter(|id| !overlap_all.contains(id.as_str()))
        .cloned()
        .collect();
    departed_ids.extend(left_ids);
    if let Err(e) = state
        .storage
        .set_ews_sync_state_with_seeds(
            owner,
            &folder_id,
            &changes.new_state,
            &pending_seeds,
            &seeded_ids.iter().cloned().collect::<Vec<_>>(),
            &departed_ids,
        )
        .await
    {
        tracing::error!(folder_id = %folder_id, error = %e, "Failed to set EWS email sync state; failing closed");
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorServerBusy",
            "Failed to persist the email sync state",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }

    // A page that reported no change is the end of the change set; a page that
    // came back at the `maxChanges` cap (`has_more_changes`) was clipped, so
    // more changes remain behind the returned state and the client must
    // continue from it. A flag scan that hit its change budget also left
    // undelivered `<t:Update>`s behind its held position, so the range is not
    // complete either — the client must sync again to drain them.
    let includes_last = if changes.has_more_changes || keyword_scan.deferred {
        "false"
    } else {
        "true"
    };

    // The outgoing `SyncState` wraps the backend query state with a FRESH nonce,
    // so it always differs from the token this response is cached under (the
    // client's incoming cursor). Without this, a quiet delta — where the backend
    // returns the SAME state the client sent — would cache its response under a
    // token the client already holds, and the replay branch (keyed on the
    // incoming cursor) would then answer every later request carrying that token
    // from the cache without consulting the backend, so a subsequent arrival or
    // flag edit would never be delivered. The nonce is recomputed per response,
    // so the client's next request never matches the previous replay entry.
    let outgoing_sync_state = encode_delta_sync_state(
        &changes.new_state,
        &uuid::Uuid::new_v4().simple().to_string(),
    );

    // Cache the EXACT response for the incoming cursor BEFORE advancing the flag
    // baseline, so a retry that echoes `old_state_token` (e.g. the HTTP response
    // was lost after the flag baseline advanced) replays it instead of
    // recomputing an empty delta. The replay write must be durable BEFORE the
    // baseline advances: a flag-only `<t:Update>` is invisible to a later
    // membership-only `Email/queryChanges`, so if the replay write failed AND the
    // baseline advanced, a lost response would leave the retry with neither a
    // cached response nor a keyword difference — the edit would be lost forever.
    // A failed write is NOT fatal to the response (it is still correct), but the
    // baseline is then HELD so the retry's scan re-reports the edit as a
    // duplicate the client resolves by ServerId.
    let replay_ok = match state
        .storage
        .set_ews_delta_replay(
            owner,
            &folder_id,
            &old_state_token,
            &outgoing_sync_state,
            &changes_xml,
            includes_last == "true",
        )
        .await
    {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(folder_id = %folder_id, error = %e, "Failed to cache the EWS email delta response for replay; holding the flag baseline");
            false
        }
    };

    // The whole change set (membership + flag updates) has now been delivered,
    // its state committed, and its replay record made durable, so the flag-scan
    // baseline rows and rotating position may advance. Advancing only here (and
    // only when the replay write succeeded) guarantees a crash before this point
    // — or a lost response whose replay could not be cached — re-scans the same
    // window rather than swallowing the update. Ids whose baseline was seeded
    // with the message's CURRENT keywords while rendering a delivered
    // Create/overlap Update are skipped: that seed is fresher than the scan
    // snapshot, so writing the snapshot would force a duplicate flag `<Change>`
    // on the next delta.
    if replay_ok {
        match crate::eas::persist_keyword_scan(
            state,
            owner,
            &folder_id,
            &keyword_scan,
            &seeded_ids,
            &undelivered_ids,
        )
        .await
        {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    owner = %owner,
                    folder_id = %folder_id,
                    "persist_keyword_scan failed on SyncFolderItems replay"
                );
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorServerBusy",
                    "Failed to persist keyword baseline",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }

    let response = format!(
        r#"<m:SyncFolderItemsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SyncFolderItemsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SyncState>{}</m:SyncState><m:IncludesLastItemInRange>{}</m:IncludesLastItemInRange><m:Changes>{}</m:Changes></m:SyncFolderItemsResponseMessage></m:ResponseMessages></m:SyncFolderItemsResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&outgoing_sync_state),
        includes_last,
        changes_xml
    );
    soap_ok(response)
}

/// One contact in an EWS contacts sync snapshot.
struct ContactSyncEntry {
    server_id: String,
    change_key: String,
    href: String,
    etag: Option<String>,
    vcard: String,
}

/// Handle EWS SyncFolderItems for the Contacts folder.
///
/// Contacts live in the backend addressbook (JMAP Contacts or CardDAV), not in
/// the calendar `item_map`, so this is a full-snapshot sync keyed on the contact
/// set's `(server_id, change_key)` pairs: when the set is unchanged the client
/// receives no changes; when it changes the altered contacts are re-sent as
/// `Update` (present before) or `Create` (new) and any contact present in the
/// previous snapshot but gone now is sent as a `Delete`. The SyncState is an
/// opaque base64 blob carrying those pairs, so it needs no server-side session.
async fn handle_sync_contacts_folder_items(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let owner = owner_from_username(&auth.username);
    let folder_id = folder_id_for(owner, DistinguishedFolder::Contacts);
    let max_changes = extract_int(body, b"MaxChangesReturned", 100);
    if max_changes == 0 || max_changes > 512 {
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorInvalidPagingMaxRows",
            "MaxChangesReturned must be between 1 and 512",
            StatusCode::OK,
        );
    }
    let shape = requested_item_shape(body);
    // [MS-OXWSXPROP] allows `AdditionalProperties` beside any base shape: a
    // client that asks for `contacts:Photo` here must get it in the
    // Create/Update, otherwise the cursor advances with the contact's current
    // ChangeKey and no later delta re-sends the photo.
    let photo_requested = requested_contact_photo(body);
    let has_picture_requested = requested_field_uri(body, "contacts:HasPicture");

    let requested_state = extract_first_tag_text(body, b"SyncState");
    let previous: HashMap<String, String> = requested_state
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "0")
        .and_then(decode_contact_sync_state)
        .map(|pairs| pairs.into_iter().collect())
        .unwrap_or_default();

    let contacts = match fetch_all_contacts(state, auth, &EwsAction::SyncFolderItems).await {
        Ok(list) => list,
        Err(resp) => return *resp,
    };

    let current: Vec<ContactSyncEntry> = contacts
        .iter()
        .map(|contact| {
            let (server_id, change_key) = contact_ids(contact);
            ContactSyncEntry {
                server_id,
                change_key,
                href: contact.href.clone(),
                etag: contact.etag.clone(),
                vcard: contact.vcard.clone(),
            }
        })
        .collect();
    let current_ids: HashSet<&str> = current.iter().map(|c| c.server_id.as_str()).collect();

    let mut changes_xml = String::new();
    let mut emitted = 0usize;
    let mut truncated = false;
    // The state handed back to the client describes exactly the contacts it has
    // now been told about: emitted creates/updates plus the contacts it already
    // knew about. A contact the page could not fit keeps its previous entry (or
    // stays absent), so the next call re-delivers it instead of losing it.
    let mut next_state: Vec<(String, String)> = Vec::new();
    for entry in current.iter() {
        // Always map the contact so a later Get/Update/Delete resolves it. This
        // write is FAIL-CLOSED: a contact whose mapping could not be stored must
        // NOT be acknowledged (its Create/Update emitted, its ChangeKey advanced
        // in the cursor) — `contact_get_item_xml` needs the mapping, so the
        // client could not open an acknowledged contact. Answer a retryable
        // error with the cursor untouched so the next Sync re-delivers it.
        if let Err(e) = state
            .storage
            .upsert_contact(
                owner,
                &entry.href,
                &entry.server_id,
                entry.etag.as_deref(),
                Some(&entry.vcard),
            )
            .await
        {
            tracing::error!(
                server_id = %entry.server_id,
                error = %e,
                "SyncFolderItems: failed to upsert contact mapping; failing closed"
            );
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorServerBusy",
                "Failed to persist the contact mapping",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }

        let prior_change_key = previous.get(&entry.server_id);
        if prior_change_key == Some(&entry.change_key) {
            next_state.push((entry.server_id.clone(), entry.change_key.clone()));
            continue;
        }
        if emitted >= max_changes {
            truncated = true;
            if let Some(ck) = prior_change_key {
                next_state.push((entry.server_id.clone(), ck.clone()));
            }
            continue;
        }
        let vcard_parsed = parse_vcard_from_data(&entry.vcard).unwrap_or_else(|_| Vcard::default());
        let tag = if prior_change_key.is_some() {
            "Update"
        } else {
            "Create"
        };
        let _ = write!(
            changes_xml,
            "<t:{tag}>{}</t:{tag}>",
            render_ews_contact(
                &entry.server_id,
                &entry.change_key,
                &vcard_parsed,
                shape,
                photo_requested,
                has_picture_requested,
            )
        );
        next_state.push((entry.server_id.clone(), entry.change_key.clone()));
        emitted += 1;
    }

    // Contacts present in the previous snapshot but absent now are deletions.
    for (id, ck) in previous.iter() {
        if current_ids.contains(id.as_str()) {
            continue;
        }
        if emitted >= max_changes {
            truncated = true;
            next_state.push((id.clone(), ck.clone()));
            continue;
        }
        let _ = write!(
            changes_xml,
            r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
            xml_escape(id)
        );
        if let Err(e) = state.storage.delete_contact(owner, id).await {
            tracing::warn!(server_id = %id, error = %e, "Failed to remove deleted contact mapping");
        }
        emitted += 1;
    }

    let includes_last = if truncated { "false" } else { "true" };
    let new_sync_state = encode_contact_sync_state(&next_state);
    if let Err(e) = state
        .storage
        .set_ews_sync_state(owner, &folder_id, &new_sync_state)
        .await
    {
        tracing::warn!(folder_id = %folder_id, error = %e, "Failed to persist contacts sync state");
    }

    let response = format!(
        r#"<m:SyncFolderItemsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SyncFolderItemsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SyncState>{}</m:SyncState><m:IncludesLastItemInRange>{}</m:IncludesLastItemInRange><m:Changes>{}</m:Changes></m:SyncFolderItemsResponseMessage></m:ResponseMessages></m:SyncFolderItemsResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&new_sync_state),
        includes_last,
        changes_xml
    );
    soap_ok(response)
}

/// Encode a contact snapshot as the opaque EWS `SyncState`: base64 of
/// `contact:` followed by the `server_id:change_key` lines (sorted so the value
/// is independent of backend enumeration order). The pairs are carried inline so
/// the state is self-contained and needs no server-side session.
fn encode_contact_sync_state(current: &[(String, String)]) -> String {
    let mut lines: Vec<String> = current
        .iter()
        .map(|(id, ck)| format!("{id}:{ck}"))
        .collect();
    lines.sort();
    STANDARD.encode(format!("contact:{}", lines.join("\n")))
}

/// Decode a contact `SyncState` back into its `(server_id, change_key)` pairs.
/// Returns `None` for a malformed or foreign cursor, which the caller treats as
/// a fresh prime.
fn decode_contact_sync_state(state: &str) -> Option<Vec<(String, String)>> {
    let raw = STANDARD.decode(state).ok()?;
    let decoded = String::from_utf8(raw).ok()?;
    let rest = decoded.strip_prefix("contact:")?;
    let mut pairs = Vec::new();
    for part in rest.split('\n') {
        if part.is_empty() {
            continue;
        }
        let (id, ck) = part.split_once(':')?;
        if id.is_empty() {
            return None;
        }
        pairs.push((id.to_string(), ck.to_string()));
    }
    Some(pairs)
}

async fn handle_sync_folder_items(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let owner = owner_from_username(&auth.username);
    if let Err(resp) = validate_requested_folder(&EwsAction::SyncFolderItems, owner, body) {
        return *resp;
    }

    // Determine the folder type from the request. `requested_folder_from_ids`
    // resolves a DistinguishedFolderId first and falls back to an explicit
    // `FolderId`/`ParentFolderId` (matching `folder_id_for`), so a request that
    // names Contacts/Inbox by their gateway-generated id (as a client does
    // after SyncFolderHierarchy/FindFolder) routes to the correct handler
    // instead of defaulting to Calendar.
    let distinguished = requested_folder_from_ids(body, owner);

    // Route email folders to JMAP-based sync
    if distinguished.is_email() && state.email_available() {
        return handle_sync_email_folder_items(state, auth, body, &distinguished).await;
    }

    // Route the Contacts folder to the contact backend (JMAP/CardDAV). Without
    // this the request would fall through to the calendar path and return
    // calendar items for a Contacts sync (AUDIT3.MD #3).
    if matches!(distinguished, DistinguishedFolder::Contacts) {
        return handle_sync_contacts_folder_items(state, auth, body).await;
    }

    let max_changes = extract_int(body, b"MaxChangesReturned", 100);
    let shape = requested_item_shape(body);
    let folder_id = folder_id_for_owner(owner);
    if max_changes == 0 || max_changes > 512 {
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorInvalidPagingMaxRows",
            "MaxChangesReturned must be between 1 and 512",
            StatusCode::OK,
        );
    }
    let requested_state = extract_first_tag_text(body, b"SyncState");
    // Whether the client actually supplied a cursor (vs. priming): captured
    // before `requested_state` is consumed below. A null/empty/"0" request is
    // a fresh prime and must never be rejected as stale.
    let client_supplied_cursor = requested_state
        .as_deref()
        .is_some_and(|s| !s.is_empty() && s != "0");
    let persisted_cursor = if client_supplied_cursor {
        None
    } else {
        match state.storage.get_ews_sync_state(owner, &folder_id).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, owner = %owner, folder_id = %folder_id, "Failed to fetch EWS sync state");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInternalServerError",
                    "An internal error occurred while fetching sync state",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    };
    let effective_state = if client_supplied_cursor {
        requested_state
    } else {
        persisted_cursor
    };
    let (requested_since, requested_upper_bound) = match parse_sync_state_marker(effective_state) {
        Ok(v) => v,
        Err(_) => {
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorInvalidSyncStateData",
                "SyncState is invalid; expected an opaque base64-encoded gateway sync blob",
                StatusCode::OK,
            );
        }
    };
    // §16 stale-watermark guard: a cursor below the pruned journal floor has
    // had part of the window it needs removed, so the incremental delta cannot
    // be reconstructed.
    //
    // Fail CLOSED: a floor-lookup error is treated as stale.
    let stale = state
        .storage
        .journal_window_stale(owner, requested_since)
        .await
        .unwrap_or(true);
    if stale && client_supplied_cursor {
        // A client-SUPPLIED stale cursor: reject so the client re-primes with a
        // null SyncState (ErrorInvalidSyncStateData is the EWS analogue of EAS
        // Sync status 3). Rejecting a null request instead would spin an
        // unrecoverable re-prime loop, because the gateway's own persisted
        // cursor is what the floor scan cannot observe.
        tracing::info!(
            owner = %owner,
            folder_id = %folder_id,
            requested_since,
            "Stale EWS SyncState below the pruned journal floor; forcing full resync"
        );
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorInvalidSyncStateData",
            "SyncState is stale; the requested change window was pruned, resync from a null SyncState",
            StatusCode::OK,
        );
    }
    // The prime's baseline is the journal head, but a fully PRUNED journal
    // reports head 0 while the owner's prune floor has moved on — a cursor of 0
    // is below that floor, so the next delta would be rejected as stale and the
    // client would re-prime forever. Cite the greater of the two, and fail
    // retryably rather than guessing a baseline when either read fails.
    let latest_seq = match (
        state.storage.get_latest_change_seq().await,
        state.storage.pruned_through(owner).await,
    ) {
        (Ok(head), Ok(floor)) => head.max(floor),
        (head, floor) => {
            tracing::error!(
                head_error = ?head.as_ref().err().map(|e| e.to_string()),
                floor_error = ?floor.as_ref().err().map(|e| e.to_string()),
                "Failed to read the journal head/prune floor for a SyncFolderItems request"
            );
            return operation_error_response(
                &EwsAction::SyncFolderItems,
                "ErrorServerBusy",
                "Failed to read sync progress; retry later",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    // The keyset cursor of an in-progress prime (if any). Its presence means
    // the last prime clipped before the whole live snapshot was delivered.
    let prime_cursor = state
        .storage
        .get_local_sync_cursor(owner, &folder_id)
        .await
        .unwrap_or(None);
    // A prime re-enumerates the live snapshot (keyset-paginated) rather than
    // walking the journal. It runs for a null-SyncState request — including a
    // stale GATEWAY-PERSISTED cursor, which is not part of the pruning floor
    // scan (`sync_state` holds only `seq:`/`journal_seq` watermarks) and so can
    // sit below the floor where a journal walk would silently deliver an
    // incomplete window — and for a request that continues an unfinished
    // prime. A healthy persisted cursor on a completed prime performs a normal
    // incremental journal delta.
    let is_prime = !client_supplied_cursor || prime_cursor.is_some();
    if stale && !client_supplied_cursor {
        tracing::info!(
            owner = %owner,
            folder_id = %folder_id,
            requested_since,
            "Stale persisted EWS cursor below the pruned journal floor; re-priming from the live snapshot"
        );
    }
    // Within a prime: a null request restarts from the beginning (dropping any
    // unfinished keyset window — the EAS Tasks/Notes `SyncKey 0` rule), while a
    // client-supplied cursor continues the keyset window it was given. The
    // baseline journal head is frozen at the prime's start so a change
    // journaled mid-prime stays above it and is delivered by the first delta
    // after the prime completes.
    let (prime_baseline, after) = if !client_supplied_cursor {
        if prime_cursor.is_some()
            && let Err(e) = state
                .storage
                .clear_local_sync_cursor(owner, &folder_id)
                .await
        {
            tracing::warn!(folder_id = %folder_id, error = %e, "Failed to reset EWS prime cursor");
        }
        (latest_seq, None)
    } else {
        match prime_cursor.as_ref() {
            Some((k, base)) => (*base, Some(k.as_str())),
            None => (latest_seq, None),
        }
    };
    let (since, upper_bound) = if is_prime {
        (prime_baseline, prime_baseline)
    } else {
        let since = requested_since;
        let ub = if requested_upper_bound > since {
            requested_upper_bound.min(latest_seq)
        } else {
            latest_seq
        };
        (since, ub)
    };
    // Load and STORE the owner's current backend calendar items BEFORE
    // enumerating the prime snapshot. The prime's keyset page is drawn from
    // `item_map`, so a brand-new owner (empty map) would otherwise enumerate no
    // rows and report a complete EMPTY prime — even though `load_current_calendar_items`
    // (called below to render) discovers and stores the backend's existing
    // events. Priming first makes those events part of the snapshot and delivers
    // them as `<t:Create>`, instead of leaving them for a later `<t:Update>`.
    let prime_loaded = if is_prime {
        match load_current_calendar_items(state, owner, auth.password.expose_secret(), None).await {
            Ok(items) => Some(items),
            Err(e) => {
                tracing::error!(error = %e, "An internal error occurred");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInternalServerError",
                    "An internal error occurred",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    } else {
        None
    };
    let journal_rows: Vec<crate::storage::JournalRow> = if is_prime {
        let limit = (max_changes as u64) + 1;
        match state
            .storage
            .list_changes_after_server_id(owner, after, limit)
            .await
        {
            Ok(rows) => rows
                .into_iter()
                .map(|r| crate::storage::JournalRow {
                    id: 0,
                    server_id: r.server_id,
                    op: "upsert".to_string(),
                    resource_href: Some(r.resource_href),
                    folder_type: None,
                })
                .collect(),
            Err(e) => {
                tracing::error!(error = %e, "An internal error occurred");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInternalServerError",
                    "An internal error occurred",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    } else {
        match state.storage.list_journal_since_seq(owner, since).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "An internal error occurred");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorInternalServerError",
                    "An internal error occurred",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    };
    // A prune can land between the floor scan above and the journal read that
    // follows it, so the window is re-checked AFTER the read: an incomplete
    // delta would otherwise be delivered as a complete one. Primes re-enumerate
    // the live snapshot and are unaffected.
    // A failed read is treated as stale (fail closed), matching every other
    // `journal_window_stale` call site.
    let window_stale = if is_prime {
        false
    } else {
        state
            .storage
            .journal_window_stale(owner, since)
            .await
            .unwrap_or(true)
    };
    if window_stale {
        tracing::info!(
            owner = %owner,
            folder_id = %folder_id,
            since,
            "EWS journal window pruned during the read; forcing full resync"
        );
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorInvalidSyncStateData",
            "SyncState is stale; the requested change window was pruned, resync from a null SyncState",
            StatusCode::OK,
        );
    }
    let items = match prime_loaded {
        Some(items) => items,
        None => {
            match load_current_calendar_items(state, owner, auth.password.expose_secret(), None)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(error = %e, "An internal error occurred");
                    return operation_error_response(
                        &EwsAction::SyncFolderItems,
                        "ErrorInternalServerError",
                        "An internal error occurred",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            }
        }
    };
    let mut current_map = HashMap::new();
    for item in items {
        current_map.insert(item.row.server_id.clone(), item);
    }
    let deleted_ids: HashSet<String> = journal_rows
        .iter()
        .filter(|r| r.op == "delete")
        .map(|r| r.server_id.clone())
        .collect();
    let has_more = journal_rows.len() > max_changes;
    let visible_rows = if has_more {
        &journal_rows[..max_changes]
    } else {
        &journal_rows[..]
    };
    // Delivery ledger for THIS sync stream. EWS carries no stream identifier on
    // the wire, so a stream is one folder's cursor — the same granularity as
    // `ews_sync_state` itself — and the scope is the folder. The ledger decides
    // `<t:Create>` (the client does not hold the item) vs `<t:Update>` (it
    // does): a `<t:Update>` for an item the client never received is dropped by
    // the client and the item is lost until a manual resync, which is exactly
    // what the old `is_prime` heuristic produced for every item that changed
    // after the prime. A null-`SyncState` request re-primes (the client has
    // forgotten its set), so its ledger starts empty.
    let delivery_scope = format!("ews-cal:{folder_id}");
    let delivered_before: HashSet<String> = if client_supplied_cursor {
        match state
            .storage
            .list_calendar_deliveries(owner, &delivery_scope)
            .await
        {
            Ok(map) => map.into_keys().collect(),
            Err(e) => {
                tracing::error!(folder_id = %folder_id, error = %e, "Failed to read the calendar delivery ledger");
                return operation_error_response(
                    &EwsAction::SyncFolderItems,
                    "ErrorServerBusy",
                    "Failed to read sync progress; retry later",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }
        }
    } else {
        HashSet::new()
    };
    let mut delivered_now: Vec<(String, String)> = Vec::new();
    let mut deleted_now: Vec<String> = Vec::new();
    let caldav = state.caldav().ok();
    let mut emitted_ids = HashSet::new();
    let mut changes_xml = String::new();
    let mut last_returned_seq = since;
    // Highest live server_id the prime delivered (keyset continuation point).
    let mut last_returned_key: Option<String> = None;
    for row in visible_rows {
        last_returned_seq = row.id;
        last_returned_key = Some(row.server_id.clone());
        if !emitted_ids.insert(row.server_id.clone()) {
            continue;
        }
        if row.op == "delete" {
            deleted_now.push(row.server_id.clone());
            let _ = write!(
                changes_xml,
                r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
                xml_escape(&row.server_id)
            );
            continue;
        }
        if let Some(item) = current_map.get(&row.server_id) {
            let ck = changekey_for_item(&item.row);
            let att_list = state
                .attachment_manager
                .get_attachments_for_item(owner, &row.server_id)
                .await
                .unwrap_or_default();
            let has_atts = !att_list.is_empty();
            let att_summaries: Vec<_> = att_list.iter().map(|a| a.to_ews_summary()).collect();
            let att_ref = if att_summaries.is_empty() {
                None
            } else {
                Some(att_summaries.as_slice())
            };
            let change_tag = if delivered_before.contains(&item.row.server_id) {
                "Update"
            } else {
                "Create"
            };
            delivered_now.push((item.row.server_id.clone(), ck.clone()));
            let _ = write!(
                changes_xml,
                r#"<t:{ct}>{}</t:{ct}>"#,
                render_ews_calendar_item_xml_with_shape(
                    &item.row.server_id,
                    &ck,
                    &item.item,
                    shape,
                    has_atts,
                    att_ref
                ),
                ct = change_tag
            );
        } else if deleted_ids.contains(&row.server_id) {
            let _ = write!(
                changes_xml,
                r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
                xml_escape(&row.server_id)
            );
        } else {
            match state
                .storage
                .get_ews_item_by_server_id(owner, &row.server_id)
                .await
            {
                Ok(Some(stored)) => {
                    let fetched: Option<(crate::calendar::CalendarItem, String)> = if stored
                        .resource_href
                        .starts_with("jmap://")
                    {
                        // A JMAP-backed event must be read through JMAP: its
                        // `jmap://calendar/{account}/{id}` href is not a CalDAV
                        // path, so the CalDAV GET below would fail for every
                        // change of such an event.
                        match fetch_jmap_calendar_item(
                            state,
                            owner,
                            auth.password.expose_secret(),
                            &stored.resource_href,
                        )
                        .await
                        {
                            Ok((item, etag)) => {
                                let effective_etag = if etag.is_empty() {
                                    stored.etag.clone().unwrap_or_default()
                                } else {
                                    etag
                                };
                                // The ChangeKey below is derived from THIS ETag:
                                // acknowledging it without persisting it would
                                // hand the client a key the stored row does not
                                // carry, so the next conditional write would fail
                                // with 412. A failed write leaves the cursor
                                // untouched and answers retryably.
                                if let Err(e) = state
                                    .storage
                                    .upsert_item_map(
                                        owner,
                                        stored.caldav_href.as_deref().unwrap_or(""),
                                        &stored.resource_href,
                                        &row.server_id,
                                        &item.uid,
                                        &effective_etag,
                                    )
                                    .await
                                {
                                    tracing::error!(
                                        server_id = %row.server_id,
                                        error = %e,
                                        "Failed to upsert item map in SyncFolderItems JMAP fetch"
                                    );
                                    return operation_error_response(
                                        &EwsAction::SyncFolderItems,
                                        "ErrorServerBusy",
                                        "Failed to record a changed event; retry later",
                                        StatusCode::SERVICE_UNAVAILABLE,
                                    );
                                }
                                Some((item, effective_etag))
                            }
                            Err(e) => {
                                tracing::warn!(
                                    server_id = %row.server_id,
                                    error = %e,
                                    "JMAP event fetch failed; not tombstoning"
                                );
                                return operation_error_response(
                                    &EwsAction::SyncFolderItems,
                                    "ErrorServerBusy",
                                    "A changed event could not be read; retry later",
                                    StatusCode::SERVICE_UNAVAILABLE,
                                );
                            }
                        }
                    } else if let Some(c) = caldav {
                        match c
                            .get_event(&stored.resource_href, owner, auth.password.expose_secret())
                            .await
                        {
                            Ok((ics, etag)) => {
                                // A 200 whose body the parser cannot read is not
                                // evidence that the event is gone: tombstoning it
                                // would erase a live item from the client. Fail
                                // retryably instead, exactly as for a transport
                                // error.
                                let Some(item) = parse_ics_event(&ics) else {
                                    tracing::error!(
                                        server_id = %row.server_id,
                                        "CalDAV event body could not be parsed; not tombstoning"
                                    );
                                    return operation_error_response(
                                        &EwsAction::SyncFolderItems,
                                        "ErrorServerBusy",
                                        "A changed event could not be read; retry later",
                                        StatusCode::SERVICE_UNAVAILABLE,
                                    );
                                };
                                let effective_etag = etag
                                    .clone()
                                    .or_else(|| stored.etag.clone())
                                    .unwrap_or_default();
                                // The response ChangeKey is derived from this
                                // ETag, so acknowledging the fetched version
                                // without persisting it would hand the client a
                                // ChangeKey the stored row does not carry and the
                                // next conditional write would fail with 412.
                                if let Err(e) = state
                                    .storage
                                    .upsert_item_map(
                                        owner,
                                        stored.caldav_href.as_deref().unwrap_or(""),
                                        &stored.resource_href,
                                        &row.server_id,
                                        &item.uid,
                                        &effective_etag,
                                    )
                                    .await
                                {
                                    tracing::error!(server_id = %row.server_id, error = %e, "Failed to upsert item map in SyncFolderItems journal fetch");
                                    return operation_error_response(
                                        &EwsAction::SyncFolderItems,
                                        "ErrorServerBusy",
                                        "Failed to record a changed event; retry later",
                                        StatusCode::SERVICE_UNAVAILABLE,
                                    );
                                }
                                Some((item, effective_etag))
                            }
                            Err(e) => {
                                // A transient CalDAV GET failure must NOT be
                                // treated as a deletion: the event may still
                                // exist, and tombstoning it would permanently
                                // remove it from the client. Return a server
                                // error so the SyncFolderItems retry re-fetches
                                // it.
                                tracing::warn!(
                                    server_id = %row.server_id,
                                    error = %e,
                                    "CalDAV event fetch failed; not tombstoning"
                                );
                                return operation_error_response(
                                    &EwsAction::SyncFolderItems,
                                    "ErrorServerBusy",
                                    "CalDAV event fetch failed; retry later",
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                );
                            }
                        }
                    } else {
                        // No CalDAV client: a deployment/transport failure, NOT
                        // evidence that the event is gone. Tombstoning here would
                        // emit a <Delete> for a live item, so answer retryably
                        // with the sync cursor unchanged.
                        tracing::warn!(
                            server_id = %row.server_id,
                            "CalDAV client unavailable for a mapped event; not tombstoning"
                        );
                        return operation_error_response(
                            &EwsAction::SyncFolderItems,
                            "ErrorServerBusy",
                            "A changed event could not be read; retry later",
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                    };
                    if let Some((item, effective_etag)) = fetched {
                        // Derive the ChangeKey from the ETag that was actually
                        // persisted above, not from the pre-fetch row.
                        let ck = changekey_for_item(&EwsItemRow {
                            server_id: stored.server_id.clone(),
                            caldav_href: stored.caldav_href.clone(),
                            resource_href: stored.resource_href.clone(),
                            uid: stored.uid.clone(),
                            etag: Some(effective_etag),
                            updated_at: stored.updated_at.clone(),
                        });
                        let change_tag = if delivered_before.contains(&row.server_id) {
                            "Update"
                        } else {
                            "Create"
                        };
                        delivered_now.push((row.server_id.clone(), ck.clone()));
                        let att_list = state
                            .attachment_manager
                            .get_attachments_for_item(owner, &row.server_id)
                            .await
                            .unwrap_or_default();
                        let att_summaries: Vec<_> =
                            att_list.iter().map(|a| a.to_ews_summary()).collect();
                        let att_ref = if att_summaries.is_empty() {
                            None
                        } else {
                            Some(att_summaries.as_slice())
                        };
                        let _ = write!(
                            changes_xml,
                            r#"<t:{ct}>{}</t:{ct}>"#,
                            render_ews_calendar_item_xml_with_shape(
                                &row.server_id,
                                &ck,
                                &item,
                                shape,
                                !att_list.is_empty(),
                                att_ref
                            ),
                            ct = change_tag
                        );
                    } else {
                        // Event gone from CalDAV — treat as delete and clean up
                        tracing::debug!(
                            server_id = %row.server_id,
                            "Event not in CalDAV window/fetchable; emitting as Delete"
                        );
                        deleted_now.push(row.server_id.clone());
                        if let Err(e) = state
                            .storage
                            .add_delete_tombstone(owner, &row.server_id)
                            .await
                        {
                            tracing::warn!(server_id = %row.server_id, error = %e, "Failed to add delete tombstone");
                        }
                        if let Err(e) = state
                            .storage
                            .delete_item_by_server_id(owner, &row.server_id)
                            .await
                        {
                            tracing::warn!(server_id = %row.server_id, error = %e, "Failed to delete item by server_id");
                        }
                        let _ = write!(
                            changes_xml,
                            r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
                            xml_escape(&row.server_id)
                        );
                    }
                }
                Ok(None) => {
                    // Not in item_map either — item was already purged; emit as Delete
                    let _ = write!(
                        changes_xml,
                        r#"<t:Delete><t:ItemId Id="{}" /></t:Delete>"#,
                        xml_escape(&row.server_id)
                    );
                }
                Err(e) => {
                    // A storage failure is NOT proof that the item is gone:
                    // emitting a Delete would remove a live item from the client
                    // and the advanced cursor would never re-offer it. Fail
                    // retryably from the same cursor instead.
                    tracing::error!(server_id = %row.server_id, error = %e, "Failed to look up a journal item; failing the sync retryably");
                    return operation_error_response(
                        &EwsAction::SyncFolderItems,
                        "ErrorServerBusy",
                        "Failed to read a changed item; retry later",
                        StatusCode::SERVICE_UNAVAILABLE,
                    );
                }
            }
        }
    }
    let includes_last = if has_more { "false" } else { "true" };
    let (next_seen_seq, next_upper_bound) = if is_prime {
        // Prime: cite the frozen baseline as the journal cursor. It is advanced
        // to the head only once the whole live snapshot has been delivered, so
        // a delta issued after a mid-prime `IncludesLastItemInRange=false` page
        // (which a client may send before the keyset pages finish) still
        // re-enters the prime rather than walking a partial journal window.
        let base = prime_baseline.max(since);
        if has_more {
            (base, base)
        } else {
            (upper_bound, upper_bound)
        }
    } else {
        let seen = if visible_rows.is_empty() {
            since.max(upper_bound)
        } else {
            last_returned_seq
        };
        let ub = if includes_last == "true" {
            seen
        } else {
            upper_bound
        };
        (seen, ub)
    };
    // The prime's keyset progress is carried in `local_sync_cursor`, mirroring
    // the EAS Tasks/Notes windowed initial sync: the highest delivered live
    // server_id with the frozen baseline, or no cursor once the whole snapshot
    // fits. It is written INSIDE the commit below, together with the SyncState
    // and the ledger: the response cites the frozen baseline, so the follow-up
    // is routed to a prime CONTINUATION keyed on this cursor. A cursor written
    // ahead of a failed commit would make the client's retry (same SyncState,
    // response lost) resume AFTER the page it never received — silently
    // dropping the rest of the snapshot.
    let prime_cursor = if !is_prime {
        crate::storage::EwsPrimeCursor::Keep
    } else if has_more {
        match last_returned_key.as_deref() {
            Some(k) => crate::storage::EwsPrimeCursor::Set {
                last_key: k,
                base_seq: prime_baseline,
            },
            None => crate::storage::EwsPrimeCursor::Keep,
        }
    } else {
        crate::storage::EwsPrimeCursor::Clear
    };
    let new_sync_state = encode_sync_state_cursor(next_seen_seq, next_upper_bound);
    // Fail CLOSED: the delivery ledger and the cited cursor must commit
    // together. A ledger advanced past an unpersisted cursor would make the
    // client's retry report `<t:Update>` for items it never received.
    if let Err(e) = state
        .storage
        .commit_ews_calendar_sync(
            owner,
            &folder_id,
            &delivery_scope,
            &new_sync_state,
            !client_supplied_cursor,
            &delivered_now,
            &deleted_now,
            prime_cursor,
        )
        .await
    {
        tracing::error!(folder_id = %folder_id, error = %e, "Failed to commit EWS calendar sync state; refusing to acknowledge the window");
        return operation_error_response(
            &EwsAction::SyncFolderItems,
            "ErrorServerBusy",
            "Failed to persist sync progress; retry later",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    let response = format!(
        r#"<m:SyncFolderItemsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SyncFolderItemsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SyncState>{}</m:SyncState><m:IncludesLastItemInRange>{}</m:IncludesLastItemInRange><m:Changes>{}</m:Changes></m:SyncFolderItemsResponseMessage></m:ResponseMessages></m:SyncFolderItemsResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&new_sync_state),
        includes_last,
        changes_xml
    );
    soap_ok(response)
}

/// Render one user-created mail folder as a `SyncFolderHierarchy` change.
///
/// The FolderId is the folder's EAS ServerId — the JMAP mailbox id, matching
/// what `FindFolder` renders for a custom folder — so a client can address the
/// folder it just learned about. A folder parented at the hierarchy root
/// carries the MsgFolderRoot FolderId so the client can attach it.
fn render_custom_folder_change(
    owner: &str,
    folder: &crate::storage::FolderRow,
    tag: &str,
) -> String {
    let parent = if folder.parent_id.is_empty() || folder.parent_id == "0" {
        folder_id_for(owner, DistinguishedFolder::MsgFolderRoot)
    } else {
        folder.parent_id.clone()
    };
    format!(
        r#"<t:{tag}><t:Folder><t:FolderId Id="{id}" ChangeKey="1" /><t:ParentFolderId Id="{parent}" ChangeKey="1" /><t:DisplayName>{name}</t:DisplayName><t:FolderClass>IPF.Note</t:FolderClass><t:TotalCount>0</t:TotalCount><t:ChildFolderCount>0</t:ChildFolderCount><t:UnreadCount>0</t:UnreadCount></t:Folder></t:{tag}>"#,
        tag = tag,
        id = xml_escape(&folder.server_id),
        parent = xml_escape(&parent),
        name = xml_escape(&folder.display_name),
    )
}

async fn handle_sync_folder_hierarchy(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let owner = owner_from_username(&auth.username);
    // Replay any deferred folder-map prune whose backend destroy already
    // succeeded but whose mirror failed, so its `folder-delete` is journaled and
    // reaches EAS FolderSync. Each intent is reconciled against the LIVE mailbox
    // set first, so a live folder's mapping is never dropped. Non-fatal: a
    // failure leaves the pending row.
    crate::eas_folders::reconcile_deferred_folder_prunes(state, owner, &auth.password).await;
    let sync_state_key = format!("{}/folderhierarchy", owner);
    let requested_state = extract_first_tag_text(body, b"SyncState");
    let is_initial = requested_state
        .as_deref()
        .map(|s| s.is_empty())
        .unwrap_or(true);
    // Resume position: the folder-journal watermark carried in the client's
    // opaque SyncState. A token this gateway cannot decode is answered with
    // `ErrorInvalidSyncStateData` ([MS-OXWSSYNC] §2.2.4.1: the server MUST
    // reject a sync state it did not issue), which the client recovers from by
    // sending an empty SyncState — the exact full re-send a silent fallback to
    // 0 would have performed, but without pretending the cursor was understood.
    let since = if is_initial {
        0
    } else {
        match parse_sync_state_marker(requested_state.clone()) {
            Ok((seq, _)) => seq,
            Err(()) => {
                tracing::info!(
                    owner = %owner,
                    "Unreadable EWS folder-hierarchy SyncState; requesting a full resync"
                );
                return operation_error_response(
                    &EwsAction::SyncFolderHierarchy,
                    "ErrorInvalidSyncStateData",
                    "The supplied SyncState could not be decoded; re-synchronize from an empty SyncState",
                    StatusCode::OK,
                );
            }
        }
    };
    // ONE consistent read: the head is captured BEFORE the hierarchy is
    // rendered and becomes the acknowledged watermark, so a mutation journaled
    // while rendering is delivered by the next delta instead of being skipped.
    let snapshot = match state.storage.snapshot_folder_sync_data(owner, since).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "Failed to read the folder hierarchy snapshot");
            return operation_error_response(
                &EwsAction::SyncFolderHierarchy,
                "ErrorServerBusy",
                "Could not read the folder hierarchy; retry later",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    // §16 stale-cursor guard: the floor is read in the SAME transaction as the
    // journal rows, so pruning cannot advance between this decision and the
    // snapshot. A CLIENT-SUPPLIED cursor below the floor has had part of its
    // window pruned and must re-prime; the initial (null-SyncState) request is
    // exempt because it re-sends the whole hierarchy.
    if !is_initial && since < snapshot.pruned_through {
        tracing::info!(
            owner = %owner,
            since,
            floor = snapshot.pruned_through,
            "Stale EWS folder-hierarchy SyncState below the pruned journal floor; forcing full resync"
        );
        return operation_error_response(
            &EwsAction::SyncFolderHierarchy,
            "ErrorInvalidSyncStateData",
            "SyncState is stale; the requested folder change window was pruned, resync from a null SyncState",
            StatusCode::OK,
        );
    }
    let (head, journal, folders) = (snapshot.head, snapshot.journal, snapshot.folders);
    // The user-created MAIL folders this gateway knows about (EAS Type 12).
    // Calendar collections (Type 13) are not EWS folders — EWS exposes a single
    // distinguished Calendar — so they are never advertised here.
    let custom: Vec<&crate::storage::FolderRow> = folders
        .iter()
        .filter(|f| f.folder_type == 12 && resolve_folder_id(&f.server_id, owner).is_none())
        .collect();
    let changes = if is_initial {
        let count = load_current_calendar_items(state, owner, auth.password.expose_secret(), None)
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        // Return MsgFolderRoot first (clients need its FolderId for GetUserConfiguration),
        // then Calendar, then all other child folders, then the user-created ones.
        let mut changes = render_folder_hierarchy_creates(owner, count);
        for f in &custom {
            changes.push_str(&render_custom_folder_change(owner, f, "Create"));
        }
        changes
    } else {
        // Coalesce the window per folder RELATIVE to the client's cursor: a
        // folder created and deleted between two polls was never on the client,
        // so the pair is a net no-op (a bare `<Delete>` for it would name a
        // FolderId the client never received). A folder the client already knew
        // (created BEFORE this window) still gets its `<Delete>`.
        let added_in_window: std::collections::HashSet<&str> = journal
            .iter()
            .filter(|r| r.op == "folder-add")
            .map(|r| r.server_id.as_str())
            .collect();
        let deleted_in_window: std::collections::HashSet<&str> = journal
            .iter()
            .filter(|r| r.op == "folder-delete")
            .map(|r| r.server_id.as_str())
            .collect();
        // At most ONE change per folder, decided by the LAST row in the window
        // (a delete supersedes a preceding update; a repeated update collapses)
        // and emitted in the order each folder FIRST appears, so the delta still
        // reads chronologically.
        let mut first_seen: Vec<&str> = Vec::with_capacity(journal.len());
        let mut net: std::collections::HashMap<&str, &crate::storage::JournalRow> =
            std::collections::HashMap::with_capacity(journal.len());
        for row in &journal {
            let server_id = row.server_id.as_str();
            if net.insert(server_id, row).is_none() {
                first_seen.push(server_id);
            }
        }
        let mut changes = String::new();
        for server_id in first_seen {
            let Some(row) = net.get(server_id).copied() else {
                continue;
            };
            if row.op == "folder-delete" {
                // Only a Type 12 mail folder is ever advertised here (Create and
                // Update below are restricted to `custom`, which is Type 12
                // only). A Type 13 CalDAV collection that EAS created and then
                // deleted is journaled too — deleting a FolderId this client was
                // never given would be a protocol violation, so it is skipped.
                if row.folder_type == Some(12) && !added_in_window.contains(server_id) {
                    let _ = write!(
                        changes,
                        r#"<t:Delete><t:FolderId Id="{}" ChangeKey="1" /></t:Delete>"#,
                        xml_escape(&row.server_id)
                    );
                }
            } else if !deleted_in_window.contains(server_id)
                && let Some(f) = custom.iter().find(|f| f.server_id == row.server_id)
            {
                // A folder that is gone again by the end of the window is
                // covered by its `<Delete>` row above (when the client knew it).
                //
                // A folder ADDED in this window was never on the client, so its
                // first change must be a `Create` — reporting an `Update` for a
                // FolderId the client has never received would be dropped.
                let tag = if added_in_window.contains(server_id) || row.op == "folder-add" {
                    "Create"
                } else {
                    "Update"
                };
                changes.push_str(&render_custom_folder_change(owner, f, tag));
            }
        }
        changes
    };
    // The acknowledged cursor is at least the prune floor: a fully pruned
    // journal reports head 0 while the floor has moved on, and a cursor of 0
    // would be rejected as stale on the very next delta (an endless re-prime).
    let cursor = head.max(snapshot.pruned_through);
    let new_sync_state = encode_sync_state_cursor(cursor, cursor);
    if let Err(e) = state
        .storage
        .set_ews_sync_state(owner, &sync_state_key, &new_sync_state)
        .await
    {
        tracing::warn!(folder_id = %sync_state_key, error = %e, "Failed to set EWS sync state in SyncFolderHierarchy");
    }
    let response = format!(
        r#"<m:SyncFolderHierarchyResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SyncFolderHierarchyResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SyncState>{}</m:SyncState><m:IncludesLastFolderInRange>true</m:IncludesLastFolderInRange><m:Changes>{}</m:Changes></m:SyncFolderHierarchyResponseMessage></m:ResponseMessages></m:SyncFolderHierarchyResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&new_sync_state),
        changes
    );
    soap_ok(response)
}

/// The subscription request element carried inside a `<Subscribe>` body,
/// identified purely from the XML structure (not raw substring matching) so the
/// determination is namespace- and whitespace-insensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectedSubscriptionRequest {
    Pull,
    Streaming,
    /// Push subscription: server-initiated delivery to a client callback URL.
    Push,
}

/// Determine the subscription kind from the request's XML *structure* rather
/// than from raw `body.contains("…SubscriptionRequest")` substring matching.
///
/// A `Subscribe` request contains exactly one of `PullSubscriptionRequest`,
/// `StreamingSubscriptionRequest`, or `PushSubscriptionRequest` as a child of
/// its envelope body (MS-OXWSNTIF 3.1.4.3.3.2). Instead of brittle string
/// matching (which is namespace- and formatting-sensitive — a renamed prefix,
/// extra whitespace or a comment could misroute the request), we walk the XML
/// event stream with `quick-xml` and pick the first such element that is
/// nested within a `Subscribe` ancestor. Element names are matched by local
/// name only, so any namespace prefix works.
fn detect_subscription_request_kind(body: &str) -> Option<DetectedSubscriptionRequest> {
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    // Depth of the innermost `Subscribe` element we're currently inside; only a
    // request element nested under Subscribe is accepted so a stray element of
    // the same name elsewhere cannot misroute detection.
    let mut subscribe_depth: i32 = 0;
    let mut kind: Option<DetectedSubscriptionRequest> = None;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == "Subscribe" {
                    subscribe_depth += 1;
                } else if kind.is_none()
                    && subscribe_depth > 0
                    && matches!(
                        name.as_ref(),
                        "PullSubscriptionRequest"
                            | "StreamingSubscriptionRequest"
                            | "PushSubscriptionRequest"
                    )
                {
                    kind = Some(match name.as_ref() {
                        "PullSubscriptionRequest" => DetectedSubscriptionRequest::Pull,
                        "StreamingSubscriptionRequest" => DetectedSubscriptionRequest::Streaming,
                        // unreachable: guarded by the `matches!` above.
                        _ => DetectedSubscriptionRequest::Push,
                    });
                }
            }
            Ok(Event::Empty(e)) if kind.is_none() && subscribe_depth > 0 => {
                let name = e.name().local_name();
                if matches!(
                    name.as_ref(),
                    "PullSubscriptionRequest"
                        | "StreamingSubscriptionRequest"
                        | "PushSubscriptionRequest"
                ) {
                    kind = Some(match name.as_ref() {
                        "PullSubscriptionRequest" => DetectedSubscriptionRequest::Pull,
                        "StreamingSubscriptionRequest" => DetectedSubscriptionRequest::Streaming,
                        _ => DetectedSubscriptionRequest::Push,
                    });
                }
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "Subscribe" => {
                if subscribe_depth > 0 {
                    subscribe_depth -= 1;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    kind
}

/// Parse the per-subscription request configuration shared by the pull and
/// streaming request types (MS-OXWSNTIF 3.1.4.3.3.3).
struct ParsedSubscriptionRequest {
    folders: Option<HashSet<String>>,
    event_types: Option<HashSet<String>>,
}

/// Parse the `<FolderIds>` and `<EventTypes>` children of a subscription
/// request body. Returns folders `None` when `SubscribeToAllFolders="true"`.
fn parse_subscription_request(body: &str) -> ParsedSubscriptionRequest {
    let subscribe_to_all =
        extract_first_attr(body, b"PullSubscriptionRequest", b"SubscribeToAllFolders")
            .map(|v| v == "true")
            .or_else(|| {
                extract_first_attr(
                    body,
                    b"StreamingSubscriptionRequest",
                    b"SubscribeToAllFolders",
                )
                .map(|v| v == "true")
            })
            .unwrap_or(false);

    let folders = if subscribe_to_all {
        None
    } else {
        let ids = extract_folder_ids_from_block(body);
        if ids.is_empty() { None } else { Some(ids) }
    };
    let event_types = {
        let types = extract_event_types(body);
        if types.is_empty() { None } else { Some(types) }
    };
    ParsedSubscriptionRequest {
        folders,
        event_types,
    }
}

/// Parse the `PushSubscriptionRequest` configuration (MS-OXWSNTIF 3.1.4.3.4.4):
/// the mandatory callback `URL`, the optional `StatusFrequency` keep-alive
/// interval (minutes, default 6), and the optional opaque `CallerData` echoed
/// back on delivery. Folder/event-type filters are read by
/// [`parse_subscription_request`], shared across all three request kinds.
fn parse_push_subscription_request(body: &str) -> PushConfig {
    let url = extract_first_tag_text(body, b"URL").unwrap_or_default();
    let status_frequency_minutes = extract_first_tag_text(body, b"StatusFrequency")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(6)
        .clamp(1, 1440);
    let caller_data = extract_first_tag_text(body, b"CallerData");
    PushConfig {
        url,
        status_frequency_minutes,
        caller_data,
    }
}

/// Extract `<t:FolderId Id="…"/>` / `<t:DistinguishedFolderId Id="…"/>`
/// values appearing inside any `*SubscriptionRequest` block.
fn extract_folder_ids_from_block(body: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_folder_ids = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "FolderIds" => {
                in_folder_ids = true;
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "FolderIds" => {
                in_folder_ids = false;
            }
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if in_folder_ids
                    && (e.name().local_name().as_ref() == "FolderId"
                        || e.name().local_name().as_ref() == "DistinguishedFolderId") =>
            {
                for a in e.attributes().flatten() {
                    if a.key.local_name().as_ref() == "Id"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        ids.insert(v.into_owned());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    ids
}

/// Extract `<t:EventType>…</t:EventType>` textual values.
fn extract_event_types(body: &str) -> HashSet<String> {
    extract_tag_texts(body, b"EventType").into_iter().collect()
}

/// Encode a per-subscription watermark counter as an opaque, URL-safe-ish string
/// the client echoes back verbatim. EWS watermarks are server-opaque.
fn encode_watermark(seq: u64) -> String {
    STANDARD.encode(seq.to_be_bytes())
}

/// Decode a client-supplied watermark back to a monotonic sequence, if it is one
/// of ours. Unknown watermarks (e.g. from a restarted server, or from a
/// different implementation) are tolerated: we treat them as "before any
/// event" (sequence 0).
fn decode_watermark(wm: &str) -> u64 {
    STANDARD
        .decode(wm.trim())
        .ok()
        .filter(|b| b.len() == std::mem::size_of::<u64>())
        .map(|b| {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&b);
            u64::from_be_bytes(arr)
        })
        .unwrap_or(0)
}

/// Render a single MS-OXWSNTIF notification event element (one of the choices
/// under `t:NotificationType`).
fn render_notification_event(
    event: &NotificationEvent,
    watermark: &str,
    timestamp: &str,
) -> String {
    // Element order is fixed by the schema: `BaseObjectChangedEventType`
    // EXTENDS `BaseNotificationEventType`, so the base's `Watermark` precedes the
    // extension's `TimeStamp` ([MS-OXWSNTIF] §2.2.4.4/§2.2.4.5).
    let ts = format!("<t:TimeStamp>{}</t:TimeStamp>", timestamp);
    let watermark_xml = format!("<t:Watermark>{}</t:Watermark>", watermark);
    match event {
        NotificationEvent::ItemCreated {
            folder_id,
            item_id,
            change_key,
            ..
        } => {
            format!(
                "<t:CreatedEvent>{wm}{ts}<t:ItemId Id=\"{iid}\" ChangeKey=\"{ck}\"/><t:ParentFolderId Id=\"{fid}\"/></t:CreatedEvent>",
                ts = ts,
                wm = watermark_xml,
                iid = xml_escape(item_id),
                ck = xml_escape(change_key),
                fid = xml_escape(folder_id),
            )
        }
        NotificationEvent::ItemModified {
            folder_id,
            item_id,
            change_key,
            ..
        } => {
            format!(
                "<t:ModifiedEvent>{wm}{ts}<t:ItemId Id=\"{iid}\" ChangeKey=\"{ck}\"/><t:ParentFolderId Id=\"{fid}\"/></t:ModifiedEvent>",
                ts = ts,
                wm = watermark_xml,
                iid = xml_escape(item_id),
                ck = xml_escape(change_key),
                fid = xml_escape(folder_id),
            )
        }
        NotificationEvent::ItemDeleted {
            folder_id, item_id, ..
        } => {
            format!(
                "<t:DeletedEvent>{wm}{ts}<t:ItemId Id=\"{iid}\"/><t:ParentFolderId Id=\"{fid}\"/></t:DeletedEvent>",
                ts = ts,
                wm = watermark_xml,
                iid = xml_escape(item_id),
                fid = xml_escape(folder_id),
            )
        }
        NotificationEvent::NewMail {
            folder_id,
            item_id,
            change_key,
            ..
        } => {
            format!(
                "<t:NewMailEvent>{wm}{ts}<t:ItemId Id=\"{iid}\" ChangeKey=\"{ck}\"/><t:ParentFolderId Id=\"{fid}\"/></t:NewMailEvent>",
                ts = ts,
                wm = watermark_xml,
                iid = xml_escape(item_id),
                ck = xml_escape(change_key),
                fid = xml_escape(folder_id),
            )
        }
        NotificationEvent::ItemMoved {
            old_folder_id,
            old_item_id,
            new_folder_id,
            new_item_id,
            change_key,
            ..
        } => {
            format!(
                "<t:MovedEvent>{wm}{ts}<t:ItemId Id=\"{iid}\" ChangeKey=\"{ck}\"/><t:ParentFolderId Id=\"{nfid}\"/><t:OldItemId Id=\"{oid}\"/><t:OldParentFolderId Id=\"{ofid}\"/></t:MovedEvent>",
                ts = ts,
                wm = watermark_xml,
                iid = xml_escape(new_item_id),
                ck = xml_escape(change_key),
                nfid = xml_escape(new_folder_id),
                oid = xml_escape(old_item_id),
                ofid = xml_escape(old_folder_id),
            )
        }
        NotificationEvent::ItemCopied {
            old_folder_id,
            old_item_id,
            new_folder_id,
            new_item_id,
            change_key,
            ..
        } => {
            format!(
                "<t:CopiedEvent>{wm}{ts}<t:ItemId Id=\"{iid}\" ChangeKey=\"{ck}\"/><t:ParentFolderId Id=\"{nfid}\"/><t:OldItemId Id=\"{oid}\"/><t:OldParentFolderId Id=\"{ofid}\"/></t:CopiedEvent>",
                ts = ts,
                wm = watermark_xml,
                iid = xml_escape(new_item_id),
                ck = xml_escape(change_key),
                nfid = xml_escape(new_folder_id),
                oid = xml_escape(old_item_id),
                ofid = xml_escape(old_folder_id),
            )
        }
    }
}

/// Render a complete `t:Notification` (one per subscription per GetEvents turn,
/// or per delivered batch in streaming).
fn render_notification(
    sub_id: &str,
    previous_watermark: Option<&str>,
    more_events: bool,
    events_xml: &str,
) -> String {
    let prev = match previous_watermark {
        Some(w) => format!("<t:PreviousWatermark>{}</t:PreviousWatermark>", w),
        None => String::new(),
    };
    let more = format!(
        "<t:MoreEvents>{}</t:MoreEvents>",
        if more_events { "true" } else { "false" }
    );
    format!(
        "<t:Notification><t:SubscriptionId>{}</t:SubscriptionId>{prev}{more}{events}</t:Notification>",
        xml_escape(sub_id),
        prev = prev,
        more = more,
        events = events_xml,
    )
}

/// Publish a mailbox store change event to all active EWS subscriptions.
///
/// This is the single hook that makes the Subscribe/GetEvents pipeline real:
/// every item CRUD handler that successfully mutates the Stalwart backend calls
/// this so subscribers observe `CreatedEvent`/`ModifiedEvent`/`DeletedEvent`
/// (and `NewMailEvent` for mail arrival).
fn publish_event(state: &AppState, event: NotificationEvent) {
    state.subscription_manager.publish(event);
}

/// HTTP transport that turns push-notification batches into outbound SOAP
/// `SendNotification` requests POSTed to a client's callback URL. Owns an HTTP
/// client (connection pool + sane timeouts) and performs the SOAP serialization
/// for the EWS push notification wire format (MS-OXWSNTIF §3.1.4.4).
pub struct EwsPushNotifier {
    client: reqwest::Client,
}

impl EwsPushNotifier {
    /// Build a notifier from an already-configured [`reqwest::Client`], so the
    /// application controls timeouts/TLS uniformly.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl PushNotifier for EwsPushNotifier {
    async fn deliver(&self, delivery: PushDelivery) -> Result<PushDeliveryStatus, ()> {
        let body = render_send_notification(&delivery);
        let url = delivery.url.clone();
        // POST the SendNotification SOAP request. The client (acting as the
        // notification server) answers 200 with a SendNotificationResponse whose
        // `SubscriptionStatus` may be `Unsubscribe` (stop pushing). SOAP 1.1
        // requires the `SOAPAction` HTTP header for the operation dispatch.
        let resp = self
            .client
            .post(&url)
            .header("Content-Type", "text/xml; charset=utf-8")
            .header(
                "SOAPAction",
                "http://schemas.microsoft.com/exchange/services/2006/messages/SendNotification",
            )
            .body(body)
            .send()
            .await;

        match resp {
            Ok(resp) if resp.status().is_success() => {
                let bytes = resp.bytes().await.map_err(|e| {
                    tracing::warn!(
                        target: "ews",
                        push_url = %redact_url(&url),
                        error = %e,
                        "Failed to read push notification response body"
                    );
                })?;
                // Honour an explicit client `SubscriptionStatus=Unsubscribe`.
                let text = String::from_utf8_lossy(&bytes);
                if extract_first_tag_text(&text, b"SubscriptionStatus").as_deref()
                    == Some("Unsubscribe")
                {
                    return Ok(PushDeliveryStatus::Unsubscribed);
                }
                Ok(PushDeliveryStatus::Delivered)
            }
            Ok(resp) => {
                tracing::warn!(
                    target: "ews",
                    status = %resp.status(),
                    push_url = %redact_url(&url),
                    "Push notification client returned a non-success status"
                );
                Err(())
            }
            Err(e) => {
                tracing::warn!(
                    target: "ews",
                    push_url = %redact_url(&url),
                    error = %e,
                    "Push notification delivery failed"
                );
                Err(())
            }
        }
    }
}

/// Reduce a callback URL to a safe, non-sensitive form for logging (strip any
/// userinfo credentials and query string, which may carry tokens).
fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

/// Classify an IP address as not appropriate for an outbound push callback
/// (SSRF protection). Rejects loopback, unspecified, multicast, broadcast,
/// link-local, private/unique-local, CGNAT (100.64.0.0/10), documentation, and
/// IPv4-mapped forms of the same. Returns `true` when the address must be blocked.
fn is_internal_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_unspecified()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        // CGNAT (RFC 6598) 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0xC0) == 0x40)
        // "this network" 0.0.0.0/8
        || o[0] == 0
}

/// Classify an IP address as not appropriate for an outbound push callback
/// (SSRF protection). Rejects loopback, unspecified, multicast, broadcast,
/// link-local, private/unique-local, CGNAT (100.64.0.0/10), documentation, and
/// IPv4-mapped forms of the same. Returns `true` when the address must be blocked.
fn is_internal_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_internal_ipv4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // IPv4-mapped (::ffff:a.b.c.d): delegate to the embedded IPv4.
            if let Some(v4) = v6.to_ipv4() {
                return is_internal_ipv4(v4);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique-local fc00::/7
                || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 documentation
        }
    }
}

/// Validate a push-notification callback URL before a subscription is stored.
///
/// Rejects unsupported schemes, embedded credentials, and any host that
/// resolves to a loopback/private/link-local/metadata address (SSRF protection,
/// CWE-918). Hostnames are resolved defensively; a host that cannot be resolved
/// is rejected so a rebinding name cannot slip through as "safe". Returns a
/// human-readable rejection reason on failure.
async fn validate_push_callback_url(url_str: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url_str).map_err(|e| format!("invalid callback URL: {e}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("unsupported callback URL scheme: {other}")),
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("callback URL must not contain embedded credentials".to_string());
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "callback URL has no host".to_string())?;

    // Resolve the host (hostname or IP literal) to concrete addresses and
    // reject the subscription if any resolved address is internal.
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("callback URL host could not be resolved: {e}"))?
        .collect();

    if addrs.is_empty() {
        return Err("callback URL host resolved to no addresses".to_string());
    }

    for addr in addrs {
        if is_internal_ip(addr.ip()) {
            return Err(format!(
                "callback URL resolves to a non-public address: {}",
                addr.ip()
            ));
        }
    }

    Ok(())
}

/// Render the SOAP `SendNotification` request body for a push delivery. An
/// empty `events` list produces a single `StatusEvent` keep-alive (the client
/// must answer or be considered dead, MS-OXWSNTIF §3.1.4.4.1.1); otherwise each
/// event becomes a typed event element inside a single `Notification`.
fn render_send_notification(delivery: &PushDelivery) -> String {
    let timestamp = format_ews_datetime(&Utc::now());
    let watermark_str = encode_watermark(delivery.watermark);

    let events_xml = if delivery.events.is_empty() {
        // StatusEvent keep-alive: no item data, only the current watermark
        // signalled as a `StatusEvent` (the client must answer or be considered
        // dead, MS-OXWSNTIF 3.1.4.4.1.1).
        format!(
            "<t:StatusEvent><t:Watermark>{}</t:Watermark></t:StatusEvent>",
            watermark_str
        )
    } else {
        let mut buf = String::new();
        for (event, watermark) in &delivery.events {
            let wm = encode_watermark(*watermark);
            buf.push_str(&render_notification_event(event, &wm, &timestamp));
        }
        buf
    };

    // Push notifications carry per-event watermarks and omit the optional
    // `PreviousWatermark` element (that is a GetEvents/streaming concern); the
    // `StatusEvent` keep-alive above already encodes the current watermark.
    let notification = render_notification(&delivery.subscription_id, None, false, &events_xml);

    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>
    {}
  </s:Header>
  <s:Body>
    <m:SendNotification xmlns:m="{msg}" xmlns:t="{typ}">
      <m:ResponseMessages>
        <m:SendNotificationResponseMessage ResponseClass="Success">
          <m:ResponseCode>NoError</m:ResponseCode>
          {notification}
        </m:SendNotificationResponseMessage>
      </m:ResponseMessages>
    </m:SendNotification>
  </s:Body>
</s:Envelope>"#,
        version::current().render_ews_header(EWS_TYPE_NS),
        msg = EWS_MSG_NS,
        typ = EWS_TYPE_NS,
    )
}

async fn handle_subscribe(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let parsed = parse_subscription_request(body);

    // Determine subscription kind from the XML *structure* (the actual child
    // element of `<Subscribe>`), not from raw `body.contains(…)` substring
    // matching, which is namespace- and formatting-sensitive (MS-OXWSNTIF
    // 3.1.4.3.3.2). Each kind maps to its own creation path below.
    let requested = detect_subscription_request_kind(body);

    // Push subscriptions follow a distinct creation path (server pushes to a
    // client callback URL); Pull/Streaming share the in-memory subscription path.
    if requested == Some(DetectedSubscriptionRequest::Push) {
        return handle_push_subscribe(state, auth, body, parsed).await;
    }

    let (kind, timeout_minutes) = match requested {
        Some(DetectedSubscriptionRequest::Pull) => {
            let minutes = extract_first_tag_text(body, b"Timeout")
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&m| (1..=1440).contains(&m));
            (SubscriptionKind::Pull, minutes)
        }
        Some(DetectedSubscriptionRequest::Streaming) => (SubscriptionKind::Streaming, None),
        Some(DetectedSubscriptionRequest::Push) => {
            // The push path returns above; answer the same validation error
            // as an unrecognised request rather than panicking.
            return operation_error_response(
                &EwsAction::Subscribe,
                "ErrorInvalidRequest",
                "Subscribe request must contain a Pull, Streaming, or Push subscription request",
                StatusCode::BAD_REQUEST,
            );
        }
        None => {
            return operation_error_response(
                &EwsAction::Subscribe,
                "ErrorInvalidRequest",
                "Subscribe request must contain a Pull, Streaming, or Push subscription request",
                StatusCode::BAD_REQUEST,
            );
        }
    };

    let sub_id = state
        .subscription_manager
        .subscribe(
            &auth.username,
            kind,
            parsed.folders,
            parsed.event_types,
            timeout_minutes,
        )
        .await;

    // The initial watermark is the "subscription created" marker; subsequent
    // GetEvents calls echo the last watermark they received.
    let watermark = encode_watermark(0);

    let response = format!(
        r#"<m:SubscribeResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SubscribeResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SubscriptionId>{}</m:SubscriptionId><m:Watermark>{}</m:Watermark></m:SubscribeResponseMessage></m:ResponseMessages></m:SubscribeResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&sub_id),
        xml_escape(&watermark)
    );
    soap_ok(response)
}

/// Handle a `PushSubscriptionRequest`: parse the callback URL (required) and
/// optional `StatusFrequency`/`CallerData`, create the push subscription via the
/// notification manager, and return the `SubscriptionId` + initial `Watermark`.
/// A missing/empty URL is a client error (MS-OXWSNTIF requires `URL`).
async fn handle_push_subscribe(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
    parsed: ParsedSubscriptionRequest,
) -> Response {
    let config = parse_push_subscription_request(body);
    if config.url.trim().is_empty() {
        return operation_error_response(
            &EwsAction::Subscribe,
            "ErrorInvalidSubscriptionRequest",
            "Push subscription requires a callback URL",
            StatusCode::BAD_REQUEST,
        );
    }

    // Validate the callback destination before storing the subscription so an
    // authenticated client cannot direct the server at internal/link-local
    // endpoints (SSRF, CWE-918). Redirection is additionally disabled on the
    // outbound HTTP client.
    if let Err(reason) = validate_push_callback_url(&config.url).await {
        tracing::warn!(
            target: "ews",
            user = %auth.username,
            reason = %reason,
            "Rejected push subscription callback URL"
        );
        return operation_error_response(
            &EwsAction::Subscribe,
            "ErrorInvalidSubscriptionRequest",
            "Push subscription callback URL is not allowed",
            StatusCode::BAD_REQUEST,
        );
    }

    let sub_id = match state
        .subscription_manager
        .subscribe_push(&auth.username, parsed.folders, parsed.event_types, config)
        .await
    {
        Some(id) => id,
        None => {
            // No push transport installed (server misconfiguration): report as
            // a transient server-side failure so the client may retry rather
            // than treating the request as a permanent client error.
            return operation_error_response(
                &EwsAction::Subscribe,
                "ErrorInternalServerError",
                "Push notifications are not available on this server",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };

    let watermark = encode_watermark(0);
    let response = format!(
        r#"<m:SubscribeResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:SubscribeResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:SubscriptionId>{}</m:SubscriptionId><m:Watermark>{}</m:Watermark></m:SubscribeResponseMessage></m:ResponseMessages></m:SubscribeResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(&sub_id),
        xml_escape(&watermark)
    );
    soap_ok(response)
}

async fn handle_unsubscribe(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let Some(sub_id) = extract_first_tag_text(body, b"SubscriptionId") else {
        return operation_error_response(
            &EwsAction::Unsubscribe,
            "ErrorInvalidRequest",
            "Unsubscribe request must contain a SubscriptionId",
            StatusCode::BAD_REQUEST,
        );
    };
    let removed = state
        .subscription_manager
        .unsubscribe(&sub_id, &auth.username)
        .await;
    if removed {
        let response = format!(
            r#"<m:UnsubscribeResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:UnsubscribeResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:UnsubscribeResponseMessage></m:ResponseMessages></m:UnsubscribeResponse>"#,
            EWS_MSG_NS, EWS_TYPE_NS
        );
        soap_ok(response)
    } else {
        operation_error_response(
            &EwsAction::Unsubscribe,
            "ErrorSubscriptionNotFound",
            "The specified subscription does not exist",
            StatusCode::NOT_FOUND,
        )
    }
}

async fn handle_get_events(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let Some(sub_id) = extract_first_tag_text(body, b"SubscriptionId") else {
        return operation_error_response(
            &EwsAction::GetEvents,
            "ErrorInvalidRequest",
            "GetEvents request must contain a SubscriptionId",
            StatusCode::BAD_REQUEST,
        );
    };
    // MS-OXWSNTIF 3.1.4.1.2.1 requires a Watermark element; tolerate its
    // absence (treat as sequence 0) because some clients omit it on the first
    // call after Subscribe. When present, decode it and reconcile the internal
    // watermark to it so we never re-emit events the client already consumed
    // (avoids duplicate / skipped notifications after a restart or when the
    // client talks to an implementation that owns the watermark cursor).
    let client_watermark = extract_first_tag_text(body, b"Watermark");
    let client_seq = client_watermark.as_deref().map(decode_watermark);

    // Reject if the subscription is actually a streaming subscription: EWS
    // returns ErrorInvalidSubscription for GetEvents on a streaming subscription.
    match state
        .subscription_manager
        .subscription_kind(&sub_id, &auth.username)
        .await
    {
        Some(SubscriptionKind::Pull) => {}
        Some(SubscriptionKind::Streaming) | Some(SubscriptionKind::Push) => {
            return operation_error_response(
                &EwsAction::GetEvents,
                "ErrorInvalidSubscription",
                "GetEvents is not valid for a streaming or push subscription",
                StatusCode::BAD_REQUEST,
            );
        }
        None => {
            return operation_error_response(
                &EwsAction::GetEvents,
                "ErrorSubscriptionNotFound",
                "The specified subscription does not exist or has expired",
                StatusCode::NOT_FOUND,
            );
        }
    }

    let Some((events, prev_seq, last_seq, more)) = state
        .subscription_manager
        .pull_events_from(&sub_id, &auth.username, client_seq)
        .await
    else {
        return operation_error_response(
            &EwsAction::GetEvents,
            "ErrorSubscriptionNotFound",
            "The specified subscription does not exist or has expired",
            StatusCode::NOT_FOUND,
        );
    };

    let timestamp = Utc::now();
    let ts_xml = format_ews_datetime(&timestamp);
    let mut events_xml = String::new();
    for (i, event) in events.iter().enumerate() {
        let wm = encode_watermark(prev_seq + 1 + i as u64);
        events_xml.push_str(&render_notification_event(event, &wm, &ts_xml));
    }
    // If no events were buffered, EWS sends a StatusEvent keep-alive so the
    // client knows the subscription is still alive (MS-OXWSNTIF 2.2.4.8).
    if events.is_empty() {
        let wm = encode_watermark(last_seq);
        let _ = write!(
            events_xml,
            "<t:StatusEvent><t:Watermark>{}</t:Watermark></t:StatusEvent>",
            wm
        );
    }

    let prev_wm = (prev_seq > 0).then(|| encode_watermark(prev_seq));
    let notification = render_notification(&sub_id, prev_wm.as_deref(), more, &events_xml);

    let last_wm = encode_watermark(last_seq);

    let response = format!(
        r#"<m:GetEventsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetEventsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode>{}</m:GetEventsResponseMessage></m:ResponseMessages></m:GetEventsResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, notification
    );
    // last_wm is the watermark the client should echo back next; it is already
    // embedded per-event or in the StatusEvent above. The variable is retained
    // for clarity of the watermark accounting (no separate top-level element).
    let _ = last_wm;
    soap_ok(response)
}

/// Maximum number of distinct subscription IDs honoured by a single
/// GetStreamingEvents call (MS-OXWSNTIF 3.1.4.2.3.1 implies at least one).
const STREAMING_MAX_SUBSCRIPTIONS: usize = 32;

async fn handle_get_streaming_events(
    state: Arc<AppState>,
    auth: AuthContext,
    body: String,
) -> Response {
    // Parse <SubscriptionIds><t:SubscriptionId>…</t:SubscriptionId></…>
    let mut sub_ids: Vec<String> = extract_tag_texts(&body, b"SubscriptionId");
    if sub_ids.is_empty() {
        return operation_error_response(
            &EwsAction::GetStreamingEvents,
            "ErrorInvalidRequest",
            "GetStreamingEvents request must contain at least one SubscriptionId",
            StatusCode::BAD_REQUEST,
        );
    }
    if sub_ids.len() > STREAMING_MAX_SUBSCRIPTIONS {
        sub_ids.truncate(STREAMING_MAX_SUBSCRIPTIONS);
    }

    // ConnectionTimeout is in minutes, clamped to 1..=30
    // (StreamingSubscriptionConnectionTimeoutType, MS-OXWSNTIF 3.1.4.2.4.1).
    let timeout_minutes = extract_first_tag_text(&body, b"ConnectionTimeout")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1)
        .clamp(1, 30);
    let deadline_total = Duration::from_secs(timeout_minutes * 60);
    // Per-turn wait is short so the server can emit periodic StatusEvent
    // keep-alives and the connection stays responsive to cancellation.
    let turn_timeout = Duration::from_secs(10);

    // Validate that every requested subscription belongs to the caller and is a
    // streaming subscription. Collect the ids we will actually serve.
    let mut served: Vec<String> = Vec::new();
    let mut error_ids: Vec<String> = Vec::new();
    for sid in &sub_ids {
        match state
            .subscription_manager
            .subscription_kind(sid, &auth.username)
            .await
        {
            Some(SubscriptionKind::Streaming) => served.push(sid.clone()),
            _ => error_ids.push(sid.clone()),
        }
    }
    if served.is_empty() {
        let err_xml: String = error_ids
            .iter()
            .map(|id| format!("<t:SubscriptionId>{}</t:SubscriptionId>", xml_escape(id)))
            .collect();
        let response = format!(
            r#"<m:GetStreamingEventsResponse xmlns:m="{msg}" xmlns:t="{typ}"><m:ResponseMessages><m:GetStreamingEventsResponseMessage ResponseClass="Error"><m:MessageText>None of the requested subscriptions are valid streaming subscriptions</m:MessageText><m:ResponseCode>ErrorSubscriptionNotFound</m:ResponseCode><m:ErrorSubscriptionIds>{err}</m:ErrorSubscriptionIds></m:GetStreamingEventsResponseMessage></m:ResponseMessages></m:GetStreamingEventsResponse>"#,
            msg = EWS_MSG_NS,
            typ = EWS_TYPE_NS,
            err = err_xml
        );
        return soap_ok(response);
    }

    let mgr = state.subscription_manager.clone();
    let owner = auth.username.clone();
    let served_clone = served.clone();
    let served_err = error_ids.clone();

    // Drive the long-lived GetStreamingEvents connection from a background task
    // writing chunk Bytes to an mpsc channel consumed by a ReceiverStream. This
    // avoids pulling in a macro dependency and keeps the HTTP body as a plain
    // stream of Bytes.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    tokio::spawn(async move {
        let deadline = std::time::Instant::now() + deadline_total;
        let err_ids_xml: String = served_err
            .iter()
            .map(|id| format!("<t:SubscriptionId>{}</t:SubscriptionId>", xml_escape(id)))
            .collect();
        let mut first = true;
        let mut closed_fragment_sent = false;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                // Terminal fragment: ConnectionStatus=Closed followed by the
                // closing SOAP envelope tags so the streamed XML is well-formed.
                let final_xml = format!(
                    "{}{}",
                    streaming_fragment("", &err_ids_xml, "Closed"),
                    streaming_footer()
                );
                let _ = tx.send(Ok(Bytes::from(final_xml))).await;
                closed_fragment_sent = true;
                break;
            }

            let remaining = deadline - now;
            let turn = remaining.min(turn_timeout);

            // Poll *all* served subscriptions concurrently (item 6). The
            // previous sequential `for sid { … .await }` serialized the per-turn
            // waits, so an event for the Nth subscription was delayed by the sum
            // of the prior subscriptions' waits (up to N × turn); concurrent
            // polling bounds a turn to a single `turn` regardless of how many
            // subscriptions are served.
            let futs = served_clone.iter().map(|sid| {
                let mgr = mgr.clone();
                let owner = owner.clone();
                let recv_sid = sid.clone();
                let tuple_sid = sid.clone();
                async move {
                    let outcome = mgr.recv_one_streaming(&recv_sid, &owner, turn).await;
                    (tuple_sid, outcome)
                }
            });
            let results = futures_util::future::join_all(futs).await;

            let mut notifications_xml = String::new();
            for (sid, outcome) in results {
                match outcome {
                    Ok(Some((event, watermark))) => {
                        let ts_xml = format_ews_datetime(&Utc::now());
                        let wm = encode_watermark(watermark);
                        let event_xml = render_notification_event(&event, &wm, &ts_xml);
                        let notif = render_notification(&sid, None, false, &event_xml);
                        notifications_xml.push_str(&notif);
                    }
                    Ok(None) => {} // idle: no matching event this turn
                    Err(_) => {
                        // Subscription vanished mid-stream; surfaced via
                        // ErrorSubscriptionIds in subsequent fragments.
                        tracing::warn!(
                            subscription_id = %sid,
                            "Streaming subscription disappeared mid-connection"
                        );
                    }
                }
            }

            if notifications_xml.is_empty() {
                // Keep-alive StatusEvent per served subscription so the client
                // knows the connection is healthy between real events.
                for sid in &served_clone {
                    let status = format!(
                        "<t:Notification><t:SubscriptionId>{sid}</t:SubscriptionId><t:StatusEvent><t:Watermark>{wm}</t:Watermark></t:StatusEvent></t:Notification>",
                        sid = xml_escape(sid),
                        wm = encode_watermark(0),
                    );
                    notifications_xml.push_str(&status);
                }
            }

            let header = if first {
                first = false;
                streaming_header()
            } else {
                String::new()
            };
            let err_for_fragment = if served_err.is_empty() {
                ""
            } else {
                &err_ids_xml
            };
            let fragment = streaming_fragment(&notifications_xml, err_for_fragment, "OK");
            let chunk = format!("{header}{fragment}");
            if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                // Client disconnected; stop the connection.
                break;
            }

            // Small breather so the runtime can service cancellation/flush.
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Ensure the SOAP envelope is always closed when the stream terminates
        // (item 7). On the graceful deadline path the closing tags ride along
        // with the terminal `Closed` fragment above (`closed_fragment_sent`),
        // so only synthesize a bare footer when we exited via client disconnect
        // (or any other non-deadline break) before sending it. If the receiver
        // is already gone the send fails harmlessly and the drop closes the body.
        if !closed_fragment_sent {
            let _ = tx.send(Ok(Bytes::from(streaming_footer()))).await;
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let body = axum::body::Body::from_stream(stream);
    (
        StatusCode::OK,
        [("Content-Type", "text/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

/// XML prologue/soap envelope opening for the streaming response. Each
/// subsequent chunk appends more fragment bodies; the connection end is marked
/// by a `ConnectionStatus=Closed` fragment.
fn streaming_header() -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>
    {svi}
  </s:Header>
  <s:Body>
"#,
        svi = version::current().render_ews_header(EWS_TYPE_NS)
    )
}

/// Closing tags that balance [`streaming_header`], emitted exactly once when the
/// streaming connection terminates so the streamed XML is a well-formed SOAP
/// envelope instead of being left open mid-`<s:Body>`.
fn streaming_footer() -> String {
    "  </s:Body>\n</s:Envelope>".to_string()
}

fn streaming_fragment(
    notifications_xml: &str,
    error_ids_xml: &str,
    connection_status: &str,
) -> String {
    let err_block = if error_ids_xml.is_empty() {
        String::new()
    } else {
        format!(
            "<m:ErrorSubscriptionIds>{}</m:ErrorSubscriptionIds>",
            error_ids_xml
        )
    };
    format!(
        r#"<m:GetStreamingEventsResponse xmlns:m="{msg}" xmlns:t="{typ}"><m:ResponseMessages><m:GetStreamingEventsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Notifications>{notifs}</m:Notifications>{err}<m:ConnectionStatus>{status}</m:ConnectionStatus></m:GetStreamingEventsResponseMessage></m:ResponseMessages></m:GetStreamingEventsResponse>"#,
        msg = EWS_MSG_NS,
        typ = EWS_TYPE_NS,
        notifs = notifications_xml,
        err = err_block,
        status = connection_status,
    )
}

async fn handle_create_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    // Check for MessageDisposition — if present, this may be an email send
    let disposition = extract_first_tag_text(body, b"MessageDisposition");

    // If the body contains a <t:Message> element, handle as email
    if body.contains("<t:Message")
        && let Some(msg) = crate::email::parse_ews_message(body)
    {
        let disp = disposition.as_deref().unwrap_or("SaveOnly");
        if disp == "SendOnly" || disp == "SendAndSaveCopy" {
            if !state.cfg.email_enabled {
                return operation_error_response(
                    &EwsAction::CreateItem,
                    "ErrorInvalidRequest",
                    "Email operations are not enabled on this server",
                    StatusCode::FORBIDDEN,
                );
            }
            match crate::email::send_email(state, &msg, &auth.username, &auth.password).await {
                Ok(message_id) => {
                    let server_id = crate::email::email_server_id_from_send_result(&message_id);
                    let change_key = server_id.clone();
                    let items_xml =
                        crate::email::render_ews_message_item_xml(&server_id, &change_key, &msg);
                    publish_event(
                        state,
                        NotificationEvent::ItemCreated {
                            owner: auth.username.clone(),
                            folder_id: folder_id_for(
                                &auth.username,
                                DistinguishedFolder::SentItems,
                            ),
                            item_id: server_id.clone(),
                            change_key: change_key.clone(),
                        },
                    );
                    let response = format!(
                        r#"<m:CreateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CreateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:CreateItemResponseMessage></m:ResponseMessages></m:CreateItemResponse>"#,
                        EWS_MSG_NS, EWS_TYPE_NS, items_xml
                    );
                    return soap_ok(response);
                }
                Err(e) => {
                    tracing::error!(error = %e, "sending failed for CreateItem email");
                    let (code, text) = crate::email::ews_send_error(&e);
                    return operation_error_response(
                        &EwsAction::CreateItem,
                        code,
                        text,
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            }
        }
        // SaveOnly — save draft to Drafts mailbox via JMAP
        if !state.cfg.email_enabled {
            return operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInvalidRequest",
                "Email operations are not enabled on this server",
                StatusCode::FORBIDDEN,
            );
        }
        let jmap = match state.jmap_client.as_ref() {
            Some(j) => j,
            None => {
                return operation_error_response(
                    &EwsAction::CreateItem,
                    "ErrorInvalidRequest",
                    "JMAP not configured for draft persistence",
                    StatusCode::FORBIDDEN,
                );
            }
        };
        let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
            Ok(id) => id,
            Err(e) => {
                tracing::error!(error = %e, "CreateItem SaveOnly: failed to get JMAP account ID");
                return operation_error_response(
                    &EwsAction::CreateItem,
                    "ErrorInternalServerError",
                    "Failed to get email account",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
        match crate::email::save_draft_via_jmap(
            state,
            jmap,
            &msg,
            &account_id,
            &auth.username,
            &auth.password,
        )
        .await
        {
            Ok((server_id, change_key)) => {
                let items_xml =
                    crate::email::render_ews_message_item_xml(&server_id, &change_key, &msg);
                let response = format!(
                    r#"<m:CreateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CreateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:CreateItemResponseMessage></m:ResponseMessages></m:CreateItemResponse>"#,
                    EWS_MSG_NS, EWS_TYPE_NS, items_xml
                );
                return soap_ok(response);
            }
            Err(e) => {
                tracing::error!(error = %e, "CreateItem SaveOnly: draft save failed");
                return operation_error_response(
                    &EwsAction::CreateItem,
                    "ErrorInternalServerError",
                    "Failed to save draft",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }

    // C4: Meeting response objects — AcceptItem / DeclineItem /
    // TentativelyAcceptItem (MS-OXWSDLS §3.1.4.2.1, [MS-OXWSMTGSRC]). Outlook
    // sends these referencing the meeting request ItemId. We resolve the
    // referenced email, extract its METHOD:REQUEST iCalendar, build an iTIP
    // REPLY and deliver it to the organizer via SMTP, then accept/decline the
    // local calendar copy.
    if body.contains("<t:AcceptItem")
        || body.contains("<t:DeclineItem")
        || body.contains("<t:TentativelyAcceptItem")
    {
        return handle_meeting_response_object(state, auth, body).await;
    }

    // If the body contains a <t:Contact> element, handle as contact
    if body.contains("<t:Contact") {
        return handle_create_contact_item(state, auth, body).await;
    }

    // Fall through to calendar item handling
    let owner = owner_from_username(&auth.username);

    let calendar_folder_id = folder_id_for(owner, DistinguishedFolder::Calendar);
    let enforcement = PermissionEnforcement::new(&state.storage);
    let perm_ctx = PermissionContext::new(
        auth.username.clone(),
        owner.to_string(),
        calendar_folder_id.clone(),
    );
    match enforcement.can_create_item(&perm_ctx).await {
        Ok(true) => {}
        Ok(false) => {
            return operation_error_response(
                &EwsAction::CreateItem,
                "ErrorAccessDenied",
                "You do not have permission to create calendar items",
                StatusCode::FORBIDDEN,
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred during permission check");
            return operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "An internal error occurred during permission check",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    }

    if let Err(resp) = validate_requested_folder(&EwsAction::CreateItem, owner, body) {
        return *resp;
    }

    let item = match parse_ews_calendar_item(body) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "Failed to parse CalendarItem payload");
            return operation_error_response(
                &EwsAction::CreateItem,
                "ErrorSchemaValidation",
                "An internal error occurred while parsing the item",
                StatusCode::BAD_REQUEST,
            );
        }
    };

    let password_secret = SecretString::from(auth.password.expose_secret());

    // A1: Outlook omits ORGANIZER on newly-composed meetings; Stalwart's
    // CalDAV scheduler (RFC 6638) requires it to route REQUESTs. Default the
    // organizer to the authenticated user's primary SMTP whenever attendees are
    // present.
    let owner_email = crate::util::user_primary_email(&auth.username, &state.cfg.mail_domain);
    let mut item = item;
    crate::calendar::ensure_organizer_for_scheduling(&mut item, owner_email.as_deref());

    // A2/A3: Outlook sends SendMeetingInvitationsOrCancellations on CreateItem.
    // Stalwart's CalDAV scheduler auto-delivers REQUESTs to attendees on a PUT,
    // but a JMAP Calendar `iCalendar`-blob write does NOT trigger scheduling.
    // So when scheduling is requested (attendees present, disposition != None),
    // force the CalDAV backend; when SendToNone, strip scheduling context and
    // use whichever backend is available (no invites get sent).
    let disposition = crate::calendar::ScheduleDisposition::parse(
        extract_open_tag_attr(body, "createitem", "SendMeetingInvitationsOrCancellations")
            .or_else(|| extract_open_tag_attr(body, "createitem", "SendMeetingInvitations"))
            .as_deref(),
    );
    let scheduling_needed = match disposition {
        Some(d) => crate::calendar::scheduling_needed(&item, d),
        None => false, // Default per [MS-OXWSICAL] is SendToNone when the attribute is absent.
    };
    if matches!(
        disposition,
        Some(crate::calendar::ScheduleDisposition::SendToNone)
    ) {
        // Suppress server-side scheduling but preserve the attendee list.
        crate::calendar::mark_scheduling_client_side(&mut item);
    }

    // Try JMAP calendar first, but only when no server-side scheduling is
    // required (otherwise the JMAP blob write silently drops the iTIP) and
    // the deploy-time capability check has not proven the JMAP write path
    // lossy (`jmap_calendar_writes_enabled`).
    let result = if state.cfg.prefer_jmap_calendar
        && state.jmap_client.is_some()
        && !scheduling_needed
        && state.jmap_calendar_writes_enabled()
    {
        match try_jmap_create_calendar(state, owner, &password_secret, &item).await {
            Ok(row) => Ok(row),
            Err(JmapCreateFailure::NotCommitted(e)) => {
                tracing::warn!(error = %e, "JMAP calendar create failed, falling back to CalDAV");
                Err(e)
            }
            Err(JmapCreateFailure::CommittedUnmapped(e)) => {
                // The event IS on the JMAP backend: falling back would store a
                // second copy and orphan this one.
                tracing::error!(
                    error = %e,
                    "JMAP calendar create committed without a mapping; refusing the CalDAV fallback"
                );
                return operation_error_response(
                    &EwsAction::CreateItem,
                    "ErrorServerBusy",
                    "The item was created but could not be recorded; retry later",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }
            Err(JmapCreateFailure::Uncertain(e)) => {
                // The event MAY be on the JMAP backend: the CalDAV fallback
                // could store a second copy, so the client retries instead.
                tracing::error!(
                    error = %e,
                    "JMAP calendar create outcome unknown; refusing the CalDAV fallback"
                );
                return operation_error_response(
                    &EwsAction::CreateItem,
                    "ErrorServerBusy",
                    "The item may have been created; retry later",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }
        }
    } else {
        // CalDAV forced or JMAP not available
        Err(anyhow::anyhow!("JMAP not preferred or not available"))
    };

    // CalDAV fallback (primary if JMAP not preferred, or secondary after JMAP failure)
    let response_row = match result {
        Ok(row) => row,
        Err(_) => match create_calendar_via_caldav(state, owner, &password_secret, &item).await {
            Ok(row) => row,
            Err(resp) => return *resp,
        },
    };

    let server_id = response_row.server_id.clone();
    let change_key = changekey_for_item(&response_row);
    publish_event(
        state,
        NotificationEvent::ItemCreated {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
            item_id: server_id.clone(),
            change_key: change_key.clone(),
        },
    );
    let response = format!(
        r#"<m:CreateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CreateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:CreateItemResponseMessage></m:ResponseMessages></m:CreateItemResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        render_ews_calendar_item_xml(&server_id, &change_key, &item)
    );
    soap_ok(response)
}

/// Handle EWS UpdateItem for email messages via JMAP Email/set.
///
/// Supports common email updates: IsRead ($seen keyword), Importance ($important keyword).
async fn handle_update_email_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    item_id: &str,
    body: &str,
) -> Response {
    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "JMAP client not configured for email",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "JMAP get_account_id failed in UpdateItem email");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorItemNotFound",
                "JMAP account not found",
                StatusCode::OK,
            );
        }
    };

    // Parse IsRead from the update
    let is_read = extract_first_tag_text(body, b"IsRead").and_then(|v| v.parse::<bool>().ok());

    // Build JMAP Email/set update for keywords
    let mut keywords_update = serde_json::Map::new();
    if let Some(read) = is_read {
        if read {
            keywords_update.insert("$seen".to_string(), serde_json::Value::Bool(true));
        } else {
            keywords_update.insert("$seen".to_string(), serde_json::Value::Null);
        }
    }

    // Check for importance flag
    if body.contains("<t:Importance>High</t:Importance>") {
        keywords_update.insert("$important".to_string(), serde_json::Value::Bool(true));
    } else if body.contains("<t:Importance>Normal</t:Importance>")
        || body.contains("<t:Importance>Low</t:Importance>")
    {
        keywords_update.insert("$important".to_string(), serde_json::Value::Null);
    }

    // Extract JMAP ID from the prefix-based email server ID
    let jmap_id = match crate::email::jmap_id_from_email_server_id(item_id) {
        Some(id) => id.to_string(),
        None => {
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorItemNotFound",
                "Invalid email item ID format",
                StatusCode::OK,
            );
        }
    };

    if !keywords_update.is_empty() {
        let update = serde_json::json!({
            (jmap_id): {
                "keywords": keywords_update
            }
        });

        if let Err(e) = jmap
            .update_email(&account_id, &update, &auth.username, &auth.password)
            .await
        {
            tracing::warn!(error = %e, item_id = %item_id, "JMAP Email/set update failed");
        }
    }

    let change_key = item_id.to_string();
    publish_event(
        state,
        NotificationEvent::ItemModified {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Inbox),
            item_id: item_id.to_string(),
            change_key: change_key.clone(),
        },
    );
    let response = format!(
        r#"<m:UpdateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:UpdateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Message><t:ItemId Id="{}" ChangeKey="{}" /></t:Message></m:Items></m:UpdateItemResponseMessage></m:ResponseMessages></m:UpdateItemResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        xml_escape(item_id),
        xml_escape(&change_key)
    );
    soap_ok(response)
}

/// Load the CURRENT stored event as a `CalendarItem`, so a partial EWS
/// `UpdateItem` — which carries only the fields the client changed — can be
/// applied ON TOP of the existing event. Without this the renderer writes a
/// mostly-default item and erases every field the update did not name (times,
/// description, recurrence, attendees, …).
///
/// Returns `None` when the event cannot be loaded (an unreadable backend, or an
/// unparseable payload); the caller then falls back to the legacy blank
/// template, preserving the previous behavior for an unreadable event rather
/// than failing the update outright.
async fn load_stored_calendar_item(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    stored_item: &EwsItemRow,
) -> Option<crate::calendar::CalendarItem> {
    let href = &stored_item.resource_href;
    if href.starts_with("jmap://calendar/") {
        let jmap = state.jmap_client.as_ref()?;
        let account_id = jmap.get_account_id(owner, password).await.ok()?;
        let event_id = href
            .trim_start_matches("jmap://calendar/")
            .split('/')
            .nth(1)?;
        let (ics, _id, _etag) = jmap
            .get_calendar_event(&account_id, event_id, owner, password)
            .await
            .ok()?;
        return parse_ics_event(&ics);
    }
    let caldav = state.caldav().ok()?;
    let (ics, _etag) = caldav
        .get_event(href, owner, password.expose_secret())
        .await
        .ok()?;
    parse_ics_event(&ics)
}

async fn handle_update_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let owner = owner_from_username(&auth.username);
    let item_id = extract_first_attr(body, b"ItemId", b"Id").unwrap_or_default();

    // Contacts are gateway-mapped items keyed by a `contact-` ServerId and are
    // not present in the calendar item map; resolve them before the
    // "not in calendar DB → email" fallback below, which would otherwise
    // misroute every contact update to JMAP email.
    if item_id.starts_with("contact-")
        && (state.carddav_client.is_some() || state.jmap_client.is_some())
    {
        return handle_update_contact_item(state, auth, body).await;
    }

    // Fast path: if the item ID has the email prefix, route directly to email update
    if crate::email::is_email_server_id(&item_id) && state.email_available() {
        return handle_update_email_item(state, auth, &item_id, body).await;
    }

    // Check if this is an email update (IsRead, flag changes, etc.)
    if (body.contains("<t:IsRead>") || body.contains("<t:Message")) && state.email_available() {
        return handle_update_email_item(state, auth, &item_id, body).await;
    }

    // Also check if the item isn't in the calendar DB (may be an email)
    if !item_id.is_empty() && state.email_available() {
        let is_calendar_item = state
            .storage
            .get_ews_item_by_server_id(owner, &item_id)
            .await
            .ok()
            .flatten()
            .is_some();
        if !is_calendar_item {
            return handle_update_email_item(state, auth, &item_id, body).await;
        }
    }

    let calendar_folder_id = folder_id_for(owner, DistinguishedFolder::Calendar);
    let enforcement = PermissionEnforcement::new(&state.storage);
    let perm_ctx = PermissionContext::new(
        auth.username.clone(),
        owner.to_string(),
        calendar_folder_id.clone(),
    );
    match enforcement.can_edit_item(&perm_ctx).await {
        Ok(true) => {}
        Ok(false) => {
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorAccessDenied",
                "You do not have permission to edit this calendar item",
                StatusCode::FORBIDDEN,
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred during permission check");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "An internal error occurred during permission check",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    }
    if item_id.is_empty() {
        return operation_error_response(
            &EwsAction::UpdateItem,
            "ErrorInvalidIdMalformed",
            "UpdateItem requires ItemId/@Id",
            StatusCode::OK,
        );
    }
    let stored_item = match state
        .storage
        .get_ews_item_by_server_id(owner, &item_id)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred while loading the item");
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "An internal error occurred while loading the item",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let Some(stored_item) = stored_item else {
        return operation_error_response(
            &EwsAction::UpdateItem,
            "ErrorItemNotFound",
            "Requested item does not exist",
            StatusCode::OK,
        );
    };
    let conflict_resolution =
        extract_conflict_resolution(body).unwrap_or_else(|| "AutoResolve".to_string());
    let skip_ck_validation = matches!(
        conflict_resolution.to_ascii_lowercase().as_str(),
        "alwaysoverwrite" | "autoresolve"
    );
    if !skip_ck_validation
        && let Err(resp) = validate_item_change_key(&EwsAction::UpdateItem, body, &stored_item)
    {
        return *resp;
    }
    let password_secret = SecretString::from(auth.password.expose_secret());

    // Build the base event for the update. EWS `UpdateItem` is PARTIAL: the
    // request names only the fields the client changed, so the base MUST be the
    // event as it currently exists on the backend — otherwise the renderer would
    // write a mostly-default item and erase every unnamed field (times,
    // description, recurrence, attendees, …). When the current event cannot be
    // loaded we fall back to the legacy blank template (preserving the stored
    // UID) rather than failing the update outright.
    let mut new_item =
        match load_stored_calendar_item(state, owner, &password_secret, &stored_item).await {
            Some(item) => item,
            None => crate::calendar::CalendarItem {
                uid: stored_item
                    .uid
                    .clone()
                    .unwrap_or_else(|| stored_item.server_id.clone()),
                start: chrono::Utc::now(),
                end: chrono::Utc::now() + chrono::Duration::hours(1),
                dtstamp: Some(chrono::Utc::now()),
                ..Default::default()
            },
        };
    // The stored UID is authoritative for the resource identity; keep it even
    // when the loaded event somehow lacks one.
    if new_item.uid.is_empty() {
        new_item.uid = stored_item
            .uid
            .clone()
            .unwrap_or_else(|| stored_item.server_id.clone());
    }

    // Apply changes from the UpdateItem request to new_item
    let field_changes = parse_item_changes(body);
    // The request's timezone (`t:TimeZoneContext` header or item-level zone
    // elements inside the update payloads) for naive `Start`/`End` values —
    // without it an offset-less update is read as UTC and the meeting lands
    // at the wrong instant (§14 offset drift). A SUPPLIED zone that does not
    // resolve fails the update closed rather than guessing UTC.
    let update_zone = crate::calendar::ews_update_request_zone(body);
    if !field_changes.is_empty() {
        if let Err(crate::ews_update::EwsUpdateError::TimezoneUnresolved) =
            apply_field_changes(&mut new_item, &field_changes, update_zone)
        {
            return operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInvalidRequest",
                "UpdateItem supplied a timezone the gateway cannot resolve for its offset-less Start/End values",
                StatusCode::OK,
            );
        }
    } else {
        // Legacy field extraction (same as original)
        if let Some(v) =
            extract_ews_field(body, b"Subject").or_else(|| extract_ews_field(body, b"Value"))
        {
            new_item.subject = v;
        }
        for (tag, target) in [
            (b"Start".as_ref(), b"StartTime".as_ref()),
            (b"End".as_ref(), b"EndTime".as_ref()),
        ] {
            let Some(v) = extract_ews_field(body, tag).or_else(|| extract_ews_field(body, target))
            else {
                continue;
            };
            match crate::ews_update::parse_request_zone_datetime(&v, update_zone) {
                Ok(Some(dt)) => {
                    if tag == b"Start" {
                        new_item.start = dt;
                    } else {
                        new_item.end = dt;
                    }
                }
                Ok(None) => {}
                Err(crate::ews_update::EwsUpdateError::TimezoneUnresolved) => {
                    return operation_error_response(
                        &EwsAction::UpdateItem,
                        "ErrorInvalidRequest",
                        "UpdateItem supplied a timezone the gateway cannot resolve for its offset-less Start/End values",
                        StatusCode::OK,
                    );
                }
            }
        }
        if let Some(v) = extract_ews_field(body, b"Location") {
            new_item.location = v;
        }
        // The envelope's own `s:Body` shares the local name: a request without
        // a real body would otherwise store the envelope's indentation as the
        // event description, erasing it.
        if let Some(v) = crate::calendar::extract_ews_item_field(body, b"Body")
            .or_else(|| crate::calendar::extract_ews_item_field(body, b"TextBody"))
        {
            new_item.description = v;
        }
        if body.contains("Categories") {
            new_item.categories = extract_ews_fields(body, b"String");
        }
        if let Some(v) =
            extract_ews_field(body, b"ReminderMinutesBeforeStart").and_then(|v| v.parse().ok())
        {
            new_item.reminder = Some(v);
        }
        if let Some(v) = extract_ews_field(body, b"LegacyFreeBusyStatus") {
            new_item.busy_status = match v.as_str() {
                "Free" => Some(0),
                "Tentative" => Some(1),
                "Busy" => Some(2),
                "OOF" => Some(3),
                _ => new_item.busy_status,
            };
        }
        if let Some(v) = extract_ews_field(body, b"Sensitivity") {
            new_item.sensitivity = match v.as_str() {
                "Normal" => Some(0),
                "Personal" => Some(1),
                "Private" => Some(2),
                "Confidential" => Some(3),
                _ => new_item.sensitivity,
            };
        }
        if let Some(v) = extract_ews_field(body, b"ResponseRequested") {
            new_item.response_requested = Some(v.eq_ignore_ascii_case("true"));
        }
        if let Some(v) = extract_ews_field(body, b"DisallowNewTimeProposal") {
            new_item.disallow_new_time_proposal = Some(v.eq_ignore_ascii_case("true"));
        }
        if let Some(v) = extract_ews_field(body, b"OrganizerName") {
            new_item.organizer_name = Some(v);
        }
        if let Some(v) = extract_ews_field(body, b"OrganizerEmail") {
            new_item.organizer_email = Some(nfc(&v));
        }
        if body.contains("RequiredAttendees") || body.contains("OptionalAttendees") {
            new_item.attendees = parse_ews_attendees(body);
        }
        if body.contains("Recurrence") {
            new_item.rrule = parse_ews_recurrence(body);
        }
        if let Some(v) = crate::calendar::extract_ews_timezone_field(body, b"StartTimeZone") {
            // Outlook sends a Windows timezone name; normalise to IANA for render_ics.
            new_item.timezone = Some(crate::calendar::normalize_timezone_to_iana(&v));
        }
        if let Some(v) = crate::calendar::extract_ews_timezone_field(body, b"MeetingTimeZone") {
            new_item.timezone_blob = Some(v);
        }
        if let Some(v) = extract_ews_field(body, b"OnlineMeetingConfLink") {
            new_item.online_meeting_conf_link = Some(v);
        }
        if let Some(v) = extract_ews_field(body, b"OnlineMeetingExternalLink") {
            new_item.online_meeting_external_link = Some(v);
        }
        if let Some(v) = extract_ews_field(body, b"ClientUid") {
            new_item.client_uid = Some(v);
        }
    }

    let conflict_resolution =
        extract_conflict_resolution(body).unwrap_or_else(|| "AutoResolve".to_string());

    // A1: ensure an ORGANIZER email is present whenever the updated item still
    // has attendees; required by Stalwart's CalDAV scheduler.
    let owner_email = crate::util::user_primary_email(&auth.username, &state.cfg.mail_domain);
    crate::calendar::ensure_organizer_for_scheduling(&mut new_item, owner_email.as_deref());

    // A2/A3: honour SendMeetingInvitationsOrCancellations on UpdateItem. Outlook
    // resends REQUESTs to attendees when it asks the server to schedule; a plain
    // VEVENT PUT through CalDAV makes Stalwart auto-deliver those. JMAP calendar
    // blob writes do NOT trigger scheduling, so route to CalDAV when the
    // organizer wants invites re-sent. SendToNone marks attendees
    // SCHEDULE-AGENT=CLIENT so the roster survives without auto-scheduling.
    let upd_disposition = crate::calendar::ScheduleDisposition::parse(
        extract_open_tag_attr(body, "updateitem", "SendMeetingInvitationsOrCancellations")
            .or_else(|| extract_open_tag_attr(body, "updateitem", "SendMeetingInvitations"))
            .as_deref(),
    );
    let upd_scheduling_needed = match upd_disposition {
        Some(d) => crate::calendar::scheduling_needed(&new_item, d),
        None => false,
    };
    if matches!(
        upd_disposition,
        Some(crate::calendar::ScheduleDisposition::SendToNone)
    ) {
        crate::calendar::mark_scheduling_client_side(&mut new_item);
    }

    // Decide backend: JMAP if preferred and item looks like JMAP and client
    // available AND no scheduling is required AND the deploy-time check has
    // not proven the JMAP write path lossy; else CalDAV.
    let use_jmap = state.cfg.prefer_jmap_calendar
        && state.jmap_client.is_some()
        && stored_item.resource_href.starts_with("jmap://")
        && !upd_scheduling_needed
        && state.jmap_calendar_writes_enabled();

    let updated_row = if use_jmap {
        match try_jmap_update_calendar(
            state,
            owner,
            &password_secret,
            &stored_item,
            &new_item,
            &conflict_resolution,
        )
        .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::warn!(error = %e, "JMAP calendar update failed, falling back to CalDAV");
                // Fallback requires additional steps: must fetch existing ICS via CalDAV, then apply changes.
                // We'll have to get the existing event via CalDAV to merge, but we already built new_item from changes.
                // It's simpler: we need the existing_ics to compute new state; but we can just apply the changes on top of whatever we have.
                // However, CalDAV update requires existing_etag for If-Match unless conflict_resolution says skip.
                // We can attempt CalDAV update by performing get_event then put_event with the combined ICS.
                match update_calendar_via_caldav(
                    state,
                    owner,
                    &password_secret,
                    &stored_item,
                    &new_item,
                    &conflict_resolution,
                )
                .await
                {
                    Ok(row) => row,
                    Err(resp) => return *resp,
                }
            }
        }
    } else {
        match update_calendar_via_caldav(
            state,
            owner,
            &password_secret,
            &stored_item,
            &new_item,
            &conflict_resolution,
        )
        .await
        {
            Ok(row) => row,
            Err(resp) => return *resp,
        }
    };
    let response_row = EwsItemRow {
        server_id: stored_item.server_id.clone(),
        resource_href: updated_row.resource_href.clone(),
        uid: updated_row.uid.clone(),
        caldav_href: updated_row.caldav_href.clone(),
        etag: updated_row.etag.clone(),
        updated_at: None,
    };
    publish_event(
        state,
        NotificationEvent::ItemModified {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
            item_id: stored_item.server_id.clone(),
            change_key: changekey_for_item(&response_row),
        },
    );
    let response = format!(
        r#"<m:UpdateItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:UpdateItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{}</m:Items></m:UpdateItemResponseMessage></m:ResponseMessages></m:UpdateItemResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        render_ews_calendar_item_xml(
            &stored_item.server_id,
            &changekey_for_item(&response_row),
            &new_item
        )
    );
    soap_ok(response)
}

/// Delete an email item via JMAP Email/set.
async fn handle_delete_email_item(
    state: &Arc<AppState>,
    auth: &AuthContext,
    item_id: &str,
) -> Response {
    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "JMAP client not configured for email",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "JMAP get_account_id failed in DeleteItem email");
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorItemNotFound",
                "JMAP account not found",
                StatusCode::OK,
            );
        }
    };

    // Extract JMAP ID from the prefix-based email server ID
    let jmap_id = match crate::email::jmap_id_from_email_server_id(item_id) {
        Some(id) => id.to_string(),
        None => {
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorItemNotFound",
                "Invalid email item ID format",
                StatusCode::OK,
            );
        }
    };

    // Destroy the email via JMAP Email/set
    if let Err(e) = jmap
        .destroy_emails(&account_id, &[jmap_id], &auth.username, &auth.password)
        .await
    {
        tracing::warn!(error = %e, item_id = %item_id, "JMAP Email/set destroy failed for DeleteItem");
        // Still return success — the client may retry, and the email may have
        // already been deleted from JMAP by another path.
    }
    publish_event(
        state,
        NotificationEvent::ItemDeleted {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Inbox),
            item_id: item_id.to_string(),
        },
    );

    let response = format!(
        r#"<m:DeleteItemResponse xmlns:m="{}"><m:ResponseMessages><m:DeleteItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:DeleteItemResponseMessage></m:ResponseMessages></m:DeleteItemResponse>"#,
        EWS_MSG_NS
    );
    soap_ok(response)
}

async fn handle_delete_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let owner = owner_from_username(&auth.username);
    let item_id = extract_first_attr(body, b"ItemId", b"Id").unwrap_or_default();

    // Contacts are gateway-mapped items keyed by a `contact-` ServerId and are
    // not present in the calendar item map; resolve them before the
    // "not in calendar DB → email" fallback below, which would otherwise
    // misroute every contact delete to JMAP email.
    if item_id.starts_with("contact-")
        && (state.carddav_client.is_some() || state.jmap_client.is_some())
    {
        return handle_delete_contact_item(state, auth, body).await;
    }

    // Check if this is an email item (by em- prefix or by looking up the item)
    let is_email = crate::email::is_email_server_id(&item_id)
        || state
            .storage
            .get_ews_item_by_server_id(owner, &item_id)
            .await
            .ok()
            .flatten()
            .is_none()
            && state.email_available()
            && !item_id.is_empty();

    if is_email && state.email_available() {
        return handle_delete_email_item(state, auth, &item_id).await;
    }

    let calendar_folder_id = folder_id_for(owner, DistinguishedFolder::Calendar);
    let enforcement = PermissionEnforcement::new(&state.storage);
    let perm_ctx = PermissionContext::new(
        auth.username.clone(),
        owner.to_string(),
        calendar_folder_id.clone(),
    );
    match enforcement.can_delete_item(&perm_ctx).await {
        Ok(true) => {}
        Ok(false) => {
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorAccessDenied",
                "You do not have permission to delete this calendar item",
                StatusCode::FORBIDDEN,
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred during permission check");
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "An internal error occurred during permission check",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    }
    if item_id.is_empty() {
        return operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorInvalidIdMalformed",
            "DeleteItem requires ItemId/@Id",
            StatusCode::OK,
        );
    }
    let existing = match state
        .storage
        .get_ews_item_by_server_id(owner, &item_id)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "An internal error occurred while resolving the item");
            return operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "An internal error occurred while resolving the item",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    let Some(existing) = existing else {
        return operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorItemNotFound",
            "Requested item does not exist",
            StatusCode::OK,
        );
    };
    if let Err(resp) = validate_item_change_key(&EwsAction::DeleteItem, body, &existing) {
        return *resp;
    }

    let password_secret = SecretString::from(auth.password.expose_secret());

    // A2/A3: SendMeetingCancellations on DeleteItem decides whether Stalwart
    // auto-delivers a CANCEL to attendees. Stalwart's CalDAV scheduler does this
    // on DELETE of an organizer's event that carries attendees; a JMAP
    // CalendarEvent/set destroy does NOT. So when the client wants attendees
    // notified (default for a meeting the user owns), force CalDAV; otherwise
    // JMAP delete is fine (no iTIP sent).
    let del_disposition = crate::calendar::ScheduleDisposition::parse(
        extract_open_tag_attr(body, "deleteitem", "SendMeetingCancellations").as_deref(),
    );
    let del_scheduling_needed = match del_disposition {
        Some(d) => d.wants_scheduling(),
        None => false,
    };
    // Whether the deleted item actually had attendees (fetched lazily only when
    // scheduling matters — the stored row carries uid/etag but not the parsed
    // ICS, so resolve via the current calendar event if we must schedule).
    let had_attendees = if del_scheduling_needed {
        event_has_attendees(state, owner, &password_secret, &existing).await
    } else {
        false
    };
    let cancellation_needed = del_scheduling_needed && had_attendees;

    // Try JMAP delete first if preferred and item is JMAP-backed AND no
    // cancellation scheduling is required.
    let delete_result = if state.cfg.prefer_jmap_calendar
        && state.jmap_client.is_some()
        && existing.resource_href.starts_with("jmap://")
        && !cancellation_needed
    {
        match try_jmap_delete_calendar(state, owner, &password_secret, &existing).await {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "JMAP delete failed, falling back to CalDAV");
                Err(e)
            }
        }
    } else {
        Err(anyhow::anyhow!("JMAP not preferred or not applicable"))
    };

    // CalDAV fallback
    if delete_result.is_err() {
        match delete_calendar_via_caldav(state, owner, &password_secret, &existing).await {
            Ok(()) => {}
            Err(resp) => return *resp,
        }
    }

    // Record deletion
    if let Err(e) = state.storage.add_delete_tombstone(owner, &item_id).await {
        tracing::error!(error = %e, "Internal error");
        return operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorInternalServerError",
            "An internal error occurred while deleting the item",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }
    if let Err(e) = state
        .storage
        .delete_item_by_server_id(owner, &item_id)
        .await
    {
        tracing::error!(error = %e, owner = %owner, item_id = %item_id, "Failed to delete mapping");
        return operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorInternalServerError",
            "An internal error occurred while deleting the item",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }
    publish_event(
        state,
        NotificationEvent::ItemDeleted {
            owner: auth.username.clone(),
            folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
            item_id: item_id.clone(),
        },
    );
    let response = format!(
        r#"<m:DeleteItemResponse xmlns:m="{}"><m:ResponseMessages><m:DeleteItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:DeleteItemResponseMessage></m:ResponseMessages></m:DeleteItemResponse>"#,
        EWS_MSG_NS
    );
    soap_ok(response)
}

/// Handle EWS SendItem operation ([MS-OXWSCORE] §3.1.4.8).
///
/// `SendItemType` (§3.1.4.8.3.2) carries `ItemIds` (a NON-EMPTY array, which
/// MUST be present), an optional `SavedItemFolderId` and the required
/// `SaveItemToFolder` attribute — there is no inline `<t:Message>` in the
/// schema. Each referenced item must be a MESSAGE that is still a draft: the
/// gateway stores drafts in the Drafts mailbox, so it reads the stored RFC 822
/// blob and submits it through the same MIME pipeline EAS `SendMail` uses
/// (JMAP `EmailSubmission` first, SMTP fallback), then removes the draft — a
/// sent draft no longer belongs in Drafts. Reporting success without sending
/// (the previous behaviour for anything but an off-schema inline message)
/// would silently lose the user's message.
async fn handle_send_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    if !state.cfg.email_enabled {
        return operation_error_response(
            &EwsAction::SendItem,
            "ErrorInvalidRequest",
            "Email operations are not enabled on this server",
            StatusCode::FORBIDDEN,
        );
    }

    // `SaveItemToFolder` is required by the schema; absent → default true
    // (keep a copy in Sent). An invalid lexical form is rejected rather than
    // guessed.
    let save_item = match extract_first_attr(body, b"SendItem", b"SaveItemToFolder") {
        None => true,
        Some(v) => match parse_xs_boolean(&v) {
            Some(b) => b,
            None => {
                return operation_error_response(
                    &EwsAction::SendItem,
                    "ErrorInvalidRequest",
                    "SaveItemToFolder must be an xs:boolean (true, false, 1, 0)",
                    StatusCode::OK,
                );
            }
        },
    };
    if body.contains("SavedItemFolderId") && !save_item {
        // [MS-OXWSCDATA] §2.2.3.38.1 `ErrorInvalidSendItemSaveSettings`.
        return operation_error_response(
            &EwsAction::SendItem,
            "ErrorInvalidSendItemSaveSettings",
            "SavedItemFolderId cannot be combined with SaveItemToFolder=false",
            StatusCode::OK,
        );
    }
    // The submission pipeline keeps the sent copy in Sent Items. A client that
    // names a DIFFERENT folder must not be told the copy went there: resolve the
    // request and reject anything but Sent before anything is submitted.
    let saved_folder_id = if body.contains("SavedItemFolderId") {
        extract_first_attr(body, b"DistinguishedFolderId", b"Id")
            .or_else(|| extract_first_attr(body, b"FolderId", b"Id"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let item_ids = extract_first_attrs(body, b"ItemId", b"Id");
    if item_ids.is_empty() {
        return operation_error_response(
            &EwsAction::SendItem,
            "ErrorInvalidRequest",
            "SendItem requires a non-empty ItemIds array",
            StatusCode::OK,
        );
    }

    let Some(jmap) = state.jmap_client.as_ref() else {
        return operation_error_response(
            &EwsAction::SendItem,
            "ErrorServerBusy",
            "The mail backend is not configured",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "SendItem: failed to resolve the JMAP account");
            return operation_error_response(
                &EwsAction::SendItem,
                "ErrorServerBusy",
                "The mail backend is unavailable; retry later",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    // Resolved once: a message is a draft only while it belongs to Drafts.
    let drafts_id = match jmap
        .get_mailbox_ids_for_role(&account_id, "drafts", &auth.username, &auth.password)
        .await
    {
        Ok(ids) => ids.into_iter().next(),
        Err(e) => {
            tracing::error!(error = %e, "SendItem: failed to resolve the Drafts mailbox");
            return operation_error_response(
                &EwsAction::SendItem,
                "ErrorServerBusy",
                "The mail backend is unavailable; retry later",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    // The backend lookup runs ONLY for an id that is not already a
    // distinguished Sent alias, so an ordinary send pays no extra round trip.
    // A failed lookup is not fatal: the request is then judged on its alias
    // alone, and the submission still files the copy in Sent Items.
    if !saved_folder_id.is_empty()
        && !matches!(
            saved_folder_id.to_ascii_lowercase().as_str(),
            "5" | "sent" | "sentitems"
        )
    {
        let sent_id = match jmap
            .get_mailbox_ids_for_role(&account_id, "sent", &auth.username, &auth.password)
            .await
        {
            Ok(ids) => ids.into_iter().next(),
            Err(e) => {
                tracing::warn!(error = %e, "SendItem: failed to resolve the Sent mailbox");
                None
            }
        };
        // Outlook may send the gateway-issued Sent Items folder id (the id this
        // server rendered for `DistinguishedFolderId Id="sentitems"`) rather
        // than the backend mailbox id, so both are accepted.
        let gateway_sent_id = crate::ews_folders::folder_id_for(
            &auth.username,
            crate::ews_folders::DistinguishedFolder::SentItems,
        );
        if Some(saved_folder_id.as_str()) != sent_id.as_deref()
            && saved_folder_id != gateway_sent_id
        {
            return operation_error_response(
                &EwsAction::SendItem,
                "ErrorInvalidRequest",
                "SavedItemFolderId is not supported: the sent copy is kept in Sent Items",
                StatusCode::OK,
            );
        }
    }

    let mut resp_messages = String::new();
    for item_id in &item_ids {
        let error = match crate::email::jmap_id_from_email_server_id(item_id) {
            Some(jmap_id) if !jmap_id.is_empty() => {
                send_draft_item(
                    state,
                    jmap,
                    &account_id,
                    &auth.username,
                    &auth.password,
                    jmap_id,
                    drafts_id.as_deref(),
                    save_item,
                )
                .await
            }
            // Not a message the gateway backs with a JMAP email: only message
            // items can be sent ([MS-OXWSCDATA] §2.2.3.38.1
            // ErrorInvalidItemForOperationSendItem).
            _ => Some((
                "ErrorInvalidItemForOperationSendItem",
                "Only draft messages can be sent",
            )),
        };
        match error {
            None => resp_messages.push_str(
                r#"<m:SendItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:SendItemResponseMessage>"#,
            ),
            Some((code, text)) => {
                let _ = write!(
                    resp_messages,
                    r#"<m:SendItemResponseMessage ResponseClass="Error"><m:MessageText>{}</m:MessageText><m:ResponseCode>{}</m:ResponseCode></m:SendItemResponseMessage>"#,
                    xml_escape(text),
                    code
                );
            }
        }
    }

    let response = format!(
        r#"<m:SendItemResponse xmlns:m="{}"><m:ResponseMessages>{}</m:ResponseMessages></m:SendItemResponse>"#,
        EWS_MSG_NS, resp_messages
    );
    soap_ok(response)
}

/// Submit one stored draft ([MS-OXWSCORE] §3.1.4.8) and remove it from Drafts.
///
/// Returns `None` on success, or the `(ResponseCode, MessageText)` pair for a
/// per-item error. A draft that cannot be read, sent or confirmed is reported
/// as an error — never silently acknowledged.
#[allow(clippy::too_many_arguments)]
async fn send_draft_item(
    state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    username: &str,
    password: &SecretString,
    jmap_id: &str,
    drafts_id: Option<&str>,
    save_item: bool,
) -> Option<(&'static str, &'static str)> {
    // The email's own `blobId` IS the stored RFC 822 message (RFC 8621
    // §4.1.3), so it can be submitted verbatim through the MIME send path.
    let email = match jmap
        .get_email(account_id, jmap_id, username, password, false)
        .await
    {
        Ok(email) => email,
        Err(e) => {
            tracing::warn!(error = %e, item_id = %jmap_id, "SendItem: draft lookup failed");
            return Some((
                "ErrorServerBusy",
                "The mail backend is unavailable; retry later",
            ));
        }
    };
    let Some(email) = email else {
        return Some(("ErrorItemNotFound", "The draft no longer exists"));
    };
    // A message is a draft only while it belongs to the Drafts mailbox.
    let is_draft = email
        .mailbox_ids
        .as_ref()
        .zip(drafts_id)
        .is_some_and(|(mids, drafts)| mids.get(drafts).copied().unwrap_or(false));
    if !is_draft {
        return Some((
            "ErrorInvalidOperation",
            "Only messages still in Drafts can be sent",
        ));
    }
    let Some(blob_id) = email.blob_id.clone() else {
        return Some(("ErrorItemNotFound", "The draft has no stored message"));
    };
    let raw = match jmap
        .download_blob(account_id, &blob_id, username, password)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, item_id = %jmap_id, "SendItem: draft download failed");
            return Some((
                "ErrorServerBusy",
                "The mail backend is unavailable; retry later",
            ));
        }
    };
    if let Err(e) = crate::email::send_eas_mime_message(
        state,
        username,
        password,
        &raw,
        crate::email::EasSmartKind::SendMail,
        None,
        save_item,
    )
    .await
    {
        tracing::error!(error = %e, item_id = %jmap_id, "SendItem: submission failed");
        // Do NOT delete the draft: the user can retry and nothing is lost.
        return Some(crate::email::ews_send_error(&e));
    }

    // The draft was sent. Removing it is best-effort: a failure here must NOT
    // fail the operation, or the client would resubmit and the recipient would
    // receive a duplicate.
    if let Err(e) = jmap
        .destroy_emails(account_id, &[jmap_id.to_string()], username, password)
        .await
    {
        tracing::warn!(error = %e, item_id = %jmap_id, "SendItem: sent draft could not be removed");
    }
    None
}

/// Handle EWS MoveItem operation (MS-OXWSCORE §3.1.4.4).
///
/// Moves an item (email or calendar) between folders.
/// For email: maps to JMAP Email/set updating mailboxIds.
/// For calendar: JMAP-backed items with `prefer_jmap_calendar` are a no-op
/// move (only one calendar is exposed); CalDAV-backed items use CalDAV MOVE.
async fn handle_move_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let item_id = extract_first_attr(body, b"ItemId", b"Id").unwrap_or_default();
    let to_folder_id = extract_first_attr(body, b"DistinguishedFolderId", b"Id")
        .or_else(|| extract_first_attr(body, b"FolderId", b"Id"))
        .unwrap_or_default();

    if item_id.is_empty() || to_folder_id.is_empty() {
        return operation_error_response(
            &EwsAction::MoveItem,
            "ErrorInvalidIdMalformed",
            "MoveItem requires ItemId/@Id and a destination folder",
            StatusCode::OK,
        );
    }

    // Check if it's an email item (has em- prefix)
    if crate::email::is_email_server_id(&item_id) {
        if !state.email_available() {
            return operation_error_response(
                &EwsAction::MoveItem,
                "ErrorInvalidRequest",
                "Email operations are not enabled",
                StatusCode::FORBIDDEN,
            );
        }

        // Map DistinguishedFolderId to JMAP role
        let target_role = match to_folder_id.to_ascii_lowercase().as_str() {
            "inbox" => "inbox",
            "drafts" => "drafts",
            "sentitems" => "sent",
            "deleteditems" => "trash",
            "junkemail" => "junk",
            "outbox" => {
                // Outbox doesn't exist in JMAP; sent emails are submitted and go to Sent
                return operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorInvalidOperation",
                    "Cannot move items to Outbox",
                    StatusCode::OK,
                );
            }
            _ => {
                // Unknown folder
                return operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorInvalidOperation",
                    "Unsupported destination folder",
                    StatusCode::OK,
                );
            }
        };

        // Get JMAP client and account ID
        let jmap = match state.jmap_client.as_ref() {
            Some(jmap) => jmap,
            None => {
                return operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorInternalServerError",
                    "JMAP not configured",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
            Ok(id) => id,
            Err(e) => {
                tracing::error!(error = %e, "MoveItem: failed to get JMAP account ID");
                return operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorInternalServerError",
                    "Failed to get email account",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        // Perform the move via JMAP
        match crate::email::move_email_via_jmap(
            state,
            jmap,
            &account_id,
            &item_id,
            target_role,
            // EWS `MoveItem` carries only the destination, so the move replaces
            // the message's whole mailbox set (Exchange folders are
            // single-membership) instead of leaving it in its old folder.
            None,
            &auth.username,
            &auth.password,
        )
        .await
        {
            Ok(new_change_key) => {
                // Emit a ModifiedEvent: the item still exists with a new ChangeKey.
                // (EWS would normally emit a MovedEvent; we use ModifiedEvent because
                // this handler doesn't track the precise source folder, and a
                // ModifiedEvent is a valid, client-actionable notification.)
                publish_event(
                    state,
                    NotificationEvent::ItemModified {
                        owner: auth.username.clone(),
                        folder_id: folder_id_for(&auth.username, DistinguishedFolder::Inbox),
                        item_id: item_id.clone(),
                        change_key: new_change_key.clone(),
                    },
                );
                // Return the same ItemId, but with a new ChangeKey
                let response = format!(
                    r#"<m:MoveItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:MoveItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Message><t:ItemId Id="{}" ChangeKey="{}" /></t:Message></m:Items></m:MoveItemResponseMessage></m:ResponseMessages></m:MoveItemResponse>"#,
                    EWS_MSG_NS,
                    EWS_TYPE_NS,
                    xml_escape(&item_id),
                    xml_escape(&new_change_key)
                );
                soap_ok(response)
            }
            Err(e) => {
                tracing::error!(error = %e, "MoveItem: failed to move email via JMAP");
                operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorInternalServerError",
                    "Failed to move email",
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            }
        }
    } else {
        // Calendar items — CalDAV move
        // Validate destination folder is a calendar folder
        let dest_folder = match DistinguishedFolder::from_str(&to_folder_id) {
            Ok(f) => f,
            Err(_) => {
                // Check if it's the explicit folder ID for the default calendar
                let expected_cal_id = crate::ews_folders::folder_id_for(
                    &auth.username,
                    DistinguishedFolder::Calendar,
                );
                if to_folder_id == expected_cal_id {
                    DistinguishedFolder::Calendar
                } else {
                    return operation_error_response(
                        &EwsAction::MoveItem,
                        "ErrorInvalidOperation",
                        "Unsupported destination folder for calendar item",
                        StatusCode::OK,
                    );
                }
            }
        };
        if !dest_folder.is_calendar() {
            return operation_error_response(
                &EwsAction::MoveItem,
                "ErrorInvalidOperation",
                "Destination folder is not a calendar",
                StatusCode::OK,
            );
        }

        // Look up source item to get its resource_href and collection
        let lookup = match state
            .storage
            .get_ews_item_by_server_id(&auth.username, &item_id)
            .await
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                return operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorItemNotFound",
                    "Source calendar item not found",
                    StatusCode::OK,
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "MoveItem: failed to fetch calendar item");
                return operation_error_response(
                    &EwsAction::MoveItem,
                    "ErrorInternalServerError",
                    "Failed to fetch source item",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        // If JMAP is preferred and the item is backed by JMAP, treat the move as a no-op.
        // Only one calendar is exposed, so moving within it does not change the item.
        if state.cfg.prefer_jmap_calendar && lookup.resource_href.starts_with("jmap://") {
            // Compute ChangeKey from server_id and etag
            let change_key = changekey_for_item(&lookup);
            publish_event(
                state,
                NotificationEvent::ItemModified {
                    owner: auth.username.clone(),
                    folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
                    item_id: item_id.clone(),
                    change_key: change_key.clone(),
                },
            );
            let response = format!(
                r#"<m:MoveItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:MoveItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /></t:CalendarItem></m:Items></m:MoveItemResponseMessage></m:ResponseMessages></m:MoveItemResponse>"#,
                EWS_MSG_NS,
                EWS_TYPE_NS,
                xml_escape(&item_id),
                xml_escape(&change_key)
            );
            return soap_ok(response);
        }

        // Only ONE calendar is exposed (the destination was validated above),
        // so a calendar move is always within the same collection: the item's
        // href, ServerId and mapping are unchanged and the move is a no-op —
        // exactly the JMAP branch's documented semantics.
        //
        // The previous implementation still issued a CalDAV MOVE whose
        // Destination URL equalled the source URL. RFC 4918 §9.9.4 says a
        // server MUST NOT perform such a move (403 is expected), and any
        // cross-collection move that did rename the resource would leave
        // `item_map.resource_href` pointing at the old href, so every later
        // GetItem would 404.
        let change_key = changekey_for_item(&lookup);
        publish_event(
            state,
            NotificationEvent::ItemModified {
                owner: auth.username.clone(),
                folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
                item_id: item_id.clone(),
                change_key: change_key.clone(),
            },
        );
        let response = format!(
            r#"<m:MoveItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:MoveItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /></t:CalendarItem></m:Items></m:MoveItemResponseMessage></m:ResponseMessages></m:MoveItemResponse>"#,
            EWS_MSG_NS,
            EWS_TYPE_NS,
            xml_escape(&item_id),
            xml_escape(&change_key)
        );
        soap_ok(response)
    }
}

/// Copies an item to another folder.
/// For email: maps to JMAP `Email/copy` (RFC 8621 §4.6), which creates a NEW
/// message in the destination and leaves the source in place; the response
/// carries the copy's own ItemId.
async fn handle_copy_item(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let item_id = extract_first_attr(body, b"ItemId", b"Id").unwrap_or_default();
    let to_folder_id = extract_first_attr(body, b"DistinguishedFolderId", b"Id")
        .or_else(|| extract_first_attr(body, b"FolderId", b"Id"))
        .unwrap_or_default();

    if item_id.is_empty() || to_folder_id.is_empty() {
        return operation_error_response(
            &EwsAction::CopyItem,
            "ErrorInvalidIdMalformed",
            "CopyItem requires ItemId/@Id and a destination folder",
            StatusCode::OK,
        );
    }

    // Determine if the item is email or calendar
    if crate::email::is_email_server_id(&item_id) {
        // Email copy logic
        if !state.email_available() {
            return operation_error_response(
                &EwsAction::CopyItem,
                "ErrorInvalidRequest",
                "Email operations are not enabled",
                StatusCode::FORBIDDEN,
            );
        }

        // Map DistinguishedFolderId to JMAP role
        let target_role = match to_folder_id.to_ascii_lowercase().as_str() {
            "inbox" => "inbox",
            "drafts" => "drafts",
            "sentitems" => "sent",
            "deleteditems" => "trash",
            "junkemail" => "junk",
            "outbox" => {
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInvalidOperation",
                    "Cannot copy items to Outbox",
                    StatusCode::OK,
                );
            }
            _ => {
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInvalidOperation",
                    "Unsupported destination folder",
                    StatusCode::OK,
                );
            }
        };

        // Get JMAP client
        let jmap = match state.jmap_client.as_ref() {
            Some(jmap) => jmap,
            None => {
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInternalServerError",
                    "JMAP not configured",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        // Get account ID
        let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
            Ok(id) => id,
            Err(e) => {
                tracing::error!(error = %e, "CopyItem: failed to get JMAP account ID");
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInternalServerError",
                    "Failed to get email account",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        // Perform the copy via JMAP
        match crate::email::copy_email_via_jmap(
            state,
            jmap,
            &account_id,
            &item_id,
            target_role,
            &auth.username,
            &auth.password,
        )
        .await
        {
            Ok(new_item_id) => {
                let dest_folder = match target_role {
                    "drafts" => DistinguishedFolder::Drafts,
                    "sent" => DistinguishedFolder::SentItems,
                    "trash" => DistinguishedFolder::DeletedItems,
                    "junk" => DistinguishedFolder::JunkEmail,
                    _ => DistinguishedFolder::Inbox,
                };
                publish_event(
                    state,
                    NotificationEvent::ItemCreated {
                        owner: auth.username.clone(),
                        folder_id: folder_id_for(&auth.username, dest_folder),
                        item_id: new_item_id.clone(),
                        change_key: new_item_id.clone(),
                    },
                );
                // The ItemId must name the COPY, never the source: the client
                // uses it for every later Get/Update/Delete.
                let response = format!(
                    r#"<m:CopyItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CopyItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Message><t:ItemId Id="{}" ChangeKey="{}" /></t:Message></m:Items></m:CopyItemResponseMessage></m:ResponseMessages></m:CopyItemResponse>"#,
                    EWS_MSG_NS,
                    EWS_TYPE_NS,
                    xml_escape(&new_item_id),
                    xml_escape(&new_item_id)
                );
                soap_ok(response)
            }
            Err(e) => {
                tracing::error!(error = %e, "CopyItem: failed to copy email via JMAP");
                operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInternalServerError",
                    "Failed to copy email",
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            }
        }
    } else {
        // --- Calendar copy implementation ---
        // Only the default calendar is supported.
        // Validate destination folder is a calendar.
        let dest_folder_is_calendar = {
            let to_lower = to_folder_id.to_ascii_lowercase();
            to_lower == "1"
                || to_lower == "calendar"
                || to_folder_id
                    == crate::ews_folders::folder_id_for(
                        &auth.username,
                        crate::ews_folders::DistinguishedFolder::Calendar,
                    )
        };
        if !dest_folder_is_calendar {
            return operation_error_response(
                &EwsAction::CopyItem,
                "ErrorInvalidOperation",
                "Destination folder is not a calendar",
                StatusCode::OK,
            );
        }

        // Fetch source item from DB
        let lookup = match state
            .storage
            .get_ews_item_by_server_id(&auth.username, &item_id)
            .await
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorItemNotFound",
                    "Source calendar item not found",
                    StatusCode::OK,
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "CopyItem: failed to fetch source calendar item");
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInternalServerError",
                    "Failed to fetch source item",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

        // Backend selection: JMAP first if enabled and item is JMAP-backed
        // and the deploy-time capability check has not proven the JMAP write
        // path lossy (a copy through a lossy write path would create an
        // empty event — better to surface a failure than silent data loss).
        if state.cfg.prefer_jmap_calendar
            && lookup.resource_href.starts_with("jmap://")
            && state.jmap_calendar_writes_enabled()
        {
            // JMAP path
            let jmap = match state.jmap_client.as_ref() {
                Some(j) => j,
                None => {
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "JMAP client not available",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Parse resource_href: jmap://calendar/{account_id}/{event_id}
            let after = lookup.resource_href.trim_start_matches("jmap://calendar/");
            let parts: Vec<&str> = after.split('/').collect();
            if parts.len() != 2 {
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInvalidOperation",
                    "Invalid JMAP resource ID",
                    StatusCode::OK,
                );
            }
            let src_account_id = parts[0];
            let src_event_id = parts[1];

            // Fetch source event ICS
            let (src_ics, _event_id, _src_etag) = match jmap
                .get_calendar_event(src_account_id, src_event_id, &auth.username, &auth.password)
                .await
            {
                Ok((ics, _event_id, _src_etag)) => (ics, _event_id, _src_etag),
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: JMAP fetch failed");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Failed to fetch source event",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Parse source ics to CalendarItem
            let src_item = match parse_ics_event(&src_ics) {
                Some(item) => item,
                None => {
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInvalidOperation",
                        "Failed to parse source event",
                        StatusCode::OK,
                    );
                }
            };

            // Create copy: new UID, new DTSTAMP
            let mut copied_item = src_item.clone();
            copied_item.uid = ::uuid::Uuid::new_v4().to_string();
            copied_item.dtstamp = Some(Utc::now());
            let new_ics = render_ics(&copied_item);

            // Get account ID and default calendar ID
            let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: failed to get JMAP account ID");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Failed to get calendar account",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };
            let calendars = match jmap.query_calendars(&auth.username, &auth.password).await {
                Ok(cal) => cal,
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: failed to query calendars");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Failed to get calendars",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };
            let Some(calendar) = calendars.calendars.first() else {
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorInternalServerError",
                    "No calendar available",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            };
            let calendar_id = match calendar.id {
                Some(ref id) => id,
                None => {
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Calendar missing ID",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Create new event via CalendarEvent/set. A `PayloadDiscarded`
            // failure disables the JMAP write path for the process so the
            // CopyItem surfaces an error rather than creating an empty event.
            let (event_id, _uid, etag) = match jmap
                .set_calendar_event(SetCalendarEventParams {
                    account_id: &account_id,
                    calendar_id: Some(calendar_id),
                    event_id: None,
                    ics: &new_ics,
                    username: &auth.username,
                    password: &auth.password,
                })
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    if e.is_payload_discarded() {
                        state.disable_jmap_calendar_writes();
                    }
                    tracing::error!(error = %e, "CopyItem: JMAP create event failed");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Failed to create calendar event",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Construct server_id and resource_href
            let server_id = generate_server_id(
                state.cfg.hmac_secret(),
                &format!("jmap:{}:{}", account_id, event_id),
            );
            let resource_href = format!("jmap://calendar/{}/{}", account_id, event_id);

            // Persist the mapping. FAIL-CLOSED: without it the returned ItemId
            // can never be resolved by a later Get/Update, so a success
            // response would hand the client an unusable id. The copy IS
            // committed, so on a persistent mapping failure the event is
            // removed again — otherwise every client retry would duplicate it.
            if !persist_new_calendar_mapping(
                state,
                &auth.username,
                "",
                &resource_href,
                &server_id,
                &copied_item.uid,
                &etag,
            )
            .await
            {
                tracing::error!("CopyItem: failed to persist the copied event's mapping");
                let removed = rollback_unmapped_calendar_event(
                    state,
                    &auth.username,
                    &auth.password,
                    &account_id,
                    &event_id,
                )
                .await;
                return operation_error_response(
                    &EwsAction::CopyItem,
                    if removed {
                        "ErrorServerBusy"
                    } else {
                        "ErrorInternalServerError"
                    },
                    if removed {
                        "Failed to persist the copied event; nothing was copied"
                    } else {
                        "Failed to persist the copied event, which could not be removed again"
                    },
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }

            // Compute ChangeKey
            let change_key = changekey_for_item(&EwsItemRow {
                server_id: server_id.clone(),
                resource_href,
                uid: Some(copied_item.uid),
                caldav_href: None,
                etag: Some(etag.to_string()),
                updated_at: None,
            });
            publish_event(
                state,
                NotificationEvent::ItemCreated {
                    owner: auth.username.clone(),
                    folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
                    item_id: server_id.clone(),
                    change_key: change_key.clone(),
                },
            );

            let response = format!(
                r#"<m:CopyItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CopyItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /></t:CalendarItem></m:Items></m:CopyItemResponseMessage></m:ResponseMessages></m:CopyItemResponse>"#,
                EWS_MSG_NS,
                EWS_TYPE_NS,
                xml_escape(&server_id),
                xml_escape(&change_key)
            );
            soap_ok(response)
        } else {
            // CalDAV fallback
            let caldav = match state.caldav() {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: CalDAV client unavailable");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "CalDAV unavailable",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Fetch source event
            let (src_ics, _src_etag) = match caldav
                .get_event(
                    &lookup.resource_href,
                    &auth.username,
                    auth.password.expose_secret(),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: CalDAV get_event failed");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Failed to get source event",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Parse source ics
            let src_item = match parse_ics_event(&src_ics) {
                Some(item) => item,
                None => {
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInvalidOperation",
                        "Failed to parse source event",
                        StatusCode::OK,
                    );
                }
            };

            // Create copy: new UID and DTSTAMP
            let mut copied_item = src_item.clone();
            copied_item.uid = ::uuid::Uuid::new_v4().to_string();
            copied_item.dtstamp = Some(Utc::now());
            let new_ics = render_ics(&copied_item);

            // Destination collection: the request names the DEFAULT calendar
            // (validated above), so the copy must land there — never in the
            // SOURCE event's collection, which would silently copy the event
            // within its own calendar.
            let dest_collection = match caldav
                .find_user_calendars(&auth.username, auth.password.expose_secret())
                .await
            {
                Ok(calendars) => match calendars.into_iter().next() {
                    Some(href) => href,
                    None => {
                        return operation_error_response(
                            &EwsAction::CopyItem,
                            "ErrorServerBusy",
                            "No calendar collection is available to copy into",
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                    }
                },
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: calendar discovery failed");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorServerBusy",
                        "Could not resolve the destination calendar",
                        StatusCode::SERVICE_UNAVAILABLE,
                    );
                }
            };

            // Create new event via PUT (no If-Match)
            let (new_href, new_etag) = match caldav
                .put_event(
                    &dest_collection,
                    None,
                    &new_ics,
                    &auth.username,
                    auth.password.expose_secret(),
                    None,
                )
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    tracing::error!(error = %e, "CopyItem: CalDAV put_event failed");
                    return operation_error_response(
                        &EwsAction::CopyItem,
                        "ErrorInternalServerError",
                        "Failed to create copy",
                        StatusCode::INTERNAL_SERVER_ERROR,
                    );
                }
            };

            // Generate server_id
            let server_id = generate_server_id(state.cfg.hmac_secret(), &new_href);

            // Persist the mapping. The copy is already committed on the backend,
            // so a failure here cannot be answered with success: the returned
            // ItemId would resolve to nothing. Either the mapping becomes
            // durable, or the copy is removed again (so the retry is clean), or
            // the request fails.
            if !persist_new_calendar_mapping(
                state,
                &auth.username,
                &dest_collection,
                &new_href,
                &server_id,
                &copied_item.uid,
                &new_etag,
            )
            .await
            {
                let removed = caldav
                    .delete_event(
                        &new_href,
                        &auth.username,
                        auth.password.expose_secret(),
                        None,
                    )
                    .await
                    .is_ok();
                tracing::error!(
                    copy_removed = removed,
                    href = %new_href,
                    "CopyItem: failed to persist the copy's mapping"
                );
                return operation_error_response(
                    &EwsAction::CopyItem,
                    "ErrorServerBusy",
                    if removed {
                        "Failed to record the copy; nothing was created, retry later"
                    } else {
                        "Failed to record the copy; the created item may already exist, retry later"
                    },
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }

            // Compute ChangeKey (using CalDAV etag)
            let change_key = changekey_for_item(&EwsItemRow {
                server_id: server_id.clone(),
                resource_href: new_href.clone(),
                uid: Some(copied_item.uid),
                caldav_href: Some(dest_collection.to_string()),
                etag: Some(new_etag),
                updated_at: None,
            });
            publish_event(
                state,
                NotificationEvent::ItemCreated {
                    owner: auth.username.clone(),
                    folder_id: folder_id_for(&auth.username, DistinguishedFolder::Calendar),
                    item_id: server_id.clone(),
                    change_key: change_key.clone(),
                },
            );

            let response = format!(
                r#"<m:CopyItemResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:CopyItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="{}" ChangeKey="{}" /></t:CalendarItem></m:Items></m:CopyItemResponseMessage></m:ResponseMessages></m:CopyItemResponse>"#,
                EWS_MSG_NS,
                EWS_TYPE_NS,
                xml_escape(&server_id),
                xml_escape(&change_key)
            );
            soap_ok(response)
        }
    }
}

async fn handle_resolve_names(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let query =
        extract_first_tag_text(body, b"UnresolvedEntry").unwrap_or_else(|| auth.username.clone());
    let _search_scope = extract_first_tag_text(body, b"SearchScope")
        .unwrap_or_else(|| "ActiveDirectory".to_string());

    // Directory is optional; if not available, return empty result
    let Some(dir) = &state.directory else {
        let response = r#"<m:ResolveNamesResponse xmlns:m="urn:schemas:mail:outlook:ews" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ResponseMessages><m:ResolveNamesResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:ResolutionSet TotalItemsInView="0" IncludesLastItemInRange="true"/></m:ResolveNamesResponseMessage></m:ResponseMessages></m:ResolveNamesResponse>"#.to_string();
        return soap_ok(response);
    };

    // Perform search in blocking context
    let limit = 100;
    let query_clone = query.clone();
    let dir_clone = dir.clone();
    let search_result = match tokio::task::spawn_blocking(move || {
        dir_clone.search_blocking(&query_clone, Some(limit))
    })
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => {
            tracing::warn!(target: "ews", "Directory search error: {}", e);
            return soap_fault(
                "ErrorDirectorySearch",
                "Failed to search directory",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
        Err(e) => {
            tracing::error!(target: "ews", "Directory task join error: {}", e);
            return soap_fault(
                "ErrorDirectorySearch",
                "Directory search task failed",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Build response with resolved names.
    //
    // EWS ResolveNames does NOT expand distribution lists ([MS-OXWSRSLNM]);
    // the unresolved entry is resolved as-is if it matches a contact,
    // otherwise nothing is returned for it. Distribution list members are never
    // inlined here. If no contact matches but the address matches a
    // distribution list, the DL itself is returned as a single resolution with
    // `MailboxType=DistributionList` — `ExpandDL` is the separate operation for
    // retrieving its members.
    let mut resolution_xml = String::new();
    let mut total_items = 0;

    for contact in search_result.contacts {
        total_items += 1;
        let _ = write!(
            resolution_xml,
            r#"<t:Resolution><t:Mailbox><t:Name>{}</t:Name><t:EmailAddress>{}</t:EmailAddress><t:RoutingType>SMTP</t:RoutingType><t:MailboxType>Mailbox</t:MailboxType></t:Mailbox></t:Resolution>"#,
            xml_escape(&contact.display_name),
            xml_escape(&contact.email)
        );
    }

    // If the query resolved to no contacts, check whether it matches a
    // distribution list itself (non-expanding) and return the DL as a single
    // resolution.
    if total_items == 0 {
        let query_clone = query.clone();
        let dir_clone = dir.clone();
        if let Ok(Ok(Some(dl))) = tokio::task::spawn_blocking(move || {
            dir_clone.resolve_distribution_list_blocking(&query_clone)
        })
        .await
        {
            total_items += 1;
            let _ = write!(
                resolution_xml,
                r#"<t:Resolution><t:Mailbox><t:Name>{}</t:Name><t:EmailAddress>{}</t:EmailAddress><t:RoutingType>SMTP</t:RoutingType><t:MailboxType>DistributionList</t:MailboxType></t:Mailbox></t:Resolution>"#,
                xml_escape(&dl.display_name),
                xml_escape(&dl.email)
            );
        }
    }

    let includes_last = total_items < limit;
    let response = format!(
        r#"<m:ResolveNamesResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:ResolveNamesResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:ResolutionSet TotalItemsInView="{}" IncludesLastItemInRange="{}">{}</m:ResolutionSet></m:ResolveNamesResponseMessage></m:ResponseMessages></m:ResolveNamesResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        total_items,
        if includes_last { "true" } else { "false" },
        resolution_xml
    );
    soap_ok(response)
}

async fn handle_get_user_availability(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Each `<MailboxData>` carries its own `<Email><Address>` ([MS-OXWAVLS]
    // §3.1.4.1.3.14 example), so read the address from EACH block in request
    // order and keep the mailbox association. Scanning the whole document for
    // a bare `<EmailAddress>` matched nothing here and then fell back to the
    // caller — answering every free/busy query with the caller's own calendar.
    let mailboxes = {
        let mut parsed: Vec<String> = Vec::new();
        let mut malformed = false;
        for block in extract_all_tag_blocks(body, b"MailboxData") {
            // `FreeBusyResponse[i]` pairs with `MailboxData[i]`
            // ([MS-OXWAVLS] §3.1.4.1.3.14), so a block that carries NO usable
            // address cannot be skipped: dropping it would shift every later
            // mailbox's result onto another attendee's position. Reject the
            // whole request instead of answering someone else's calendar.
            let addr = extract_first_tag_text(&block, b"Address")
                .or_else(|| extract_first_tag_text(&block, b"EmailAddress"))
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty());
            match addr {
                Some(a) => parsed.push(a),
                None => malformed = true,
            }
        }
        if malformed {
            return operation_error_response(
                &EwsAction::GetUserAvailability,
                "ErrorInvalidRequest",
                "every MailboxData must carry an Email/Address",
                StatusCode::OK,
            );
        }
        // Some clients populate a bare `<EmailAddress>` instead; keep that as a
        // fallback, but never invent the caller's address in its place.
        if parsed.is_empty() {
            parsed = extract_tag_texts(body, b"EmailAddress")
                .into_iter()
                .filter(|v| !v.is_empty())
                .collect();
        }
        parsed
    };
    if mailboxes.is_empty() {
        return operation_error_response(
            &EwsAction::GetUserAvailability,
            "ErrorInvalidRequest",
            "GetUserAvailability requires at least one MailboxData with an Email/Address",
            StatusCode::OK,
        );
    }
    let start = extract_first_tag_text(body, b"StartTime")
        .and_then(|v| crate::calendar::parse_datetime(&v))
        .unwrap_or_else(chrono::Utc::now);
    let end = extract_first_tag_text(body, b"EndTime")
        .and_then(|v| crate::calendar::parse_datetime(&v))
        .unwrap_or_else(|| start + chrono::Duration::days(7));
    let interval = extract_first_tag_text(body, b"MergedFreeBusyIntervalInMinutes")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(30);
    let suggestion_minutes = extract_first_tag_text(body, b"MeetingDurationInMinutes")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(interval);
    let view_type = requested_freebusy_view_type(body);
    let mut combined_merged = String::new();
    let mut responses = String::new();
    for mailbox in &mailboxes {
        // The backend probe authenticates with THIS request's credentials, so
        // querying another user's mailbox would mean logging into their account
        // with the caller's password (a guaranteed failure, and a credential
        // mix-up when the two happen to share a password). Free/busy is
        // therefore answered only for the caller's own mailbox; any other target
        // gets a per-mailbox error, which is also what a directory that hides
        // other users' calendars should report.
        if !mailbox.eq_ignore_ascii_case(&auth.username) {
            tracing::debug!(
                target: "ews",
                mailbox = %mailbox,
                caller = %auth.username,
                "GetUserAvailability: target mailbox is not the authenticated user; no free/busy access"
            );
            responses.push_str(
                r#"<m:FreeBusyResponse><m:ResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorMailRecipientNotFound</m:ResponseCode><m:MessageText>Free/busy is only available for the signed-in mailbox</m:MessageText></m:ResponseMessage></m:FreeBusyResponse>"#,
            );
            continue;
        }
        let (merged, events_xml) = merged_freebusy_for_mailbox(
            state,
            mailbox,
            auth.password.expose_secret(),
            start,
            end,
            interval,
        )
        .await;
        combined_merged = if combined_merged.is_empty() {
            merged.clone()
        } else {
            merge_merged_freebusy(&combined_merged, &merged)
        };
        let _ = write!(
            responses,
            r#"<m:FreeBusyResponse><m:ResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:ResponseMessage><m:FreeBusyView><t:FreeBusyViewType>{view_type}</t:FreeBusyViewType><t:MergedFreeBusy>{merged}</t:MergedFreeBusy><t:CalendarEventArray>{events_xml}</t:CalendarEventArray></m:FreeBusyView></m:FreeBusyResponse>"#,
        );
    }
    let suggestions_xml = if body.contains("SuggestionsViewOptions") {
        suggestions_xml_for_window(&combined_merged, start, end, interval, suggestion_minutes)
    } else {
        String::new()
    };
    let response = format!(
        r#"<m:GetUserAvailabilityResponse xmlns:m="{msg_ns}" xmlns:t="{type_ns}"><m:FreeBusyResponseArray>{responses}</m:FreeBusyResponseArray>{suggestions_xml}</m:GetUserAvailabilityResponse>"#,
        msg_ns = EWS_MSG_NS,
        type_ns = EWS_TYPE_NS
    );
    soap_ok(response)
}

async fn handle_get_user_oof_settings(
    state: &Arc<AppState>,
    auth: &AuthContext,
    _body: &str,
) -> Response {
    // Determine the user whose OOF settings are being requested.
    // In EWS, the user is identified by the mailbox in the request.
    // For simplicity, we use the authenticated user.
    let username = &auth.username;

    // Get OOF settings from manager if available, else return disabled defaults.
    let settings = if let Some(oof_mgr) = &state.oof_manager {
        match oof_mgr.get_oof_settings(username, &auth.password).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(target: "ews", user = %username, error = %e, "Failed to get OOF settings");
                // Return disabled settings on error.
                crate::oof::OofSettings {
                    enabled: false,
                    external_audience: crate::oof::ExternalAudience::All,
                    internal_reply: None,
                    external_reply: None,
                    internal_body_type: 1,
                    external_body_type: 1,
                    start_time: None,
                    end_time: None,
                }
            }
        }
    } else {
        crate::oof::OofSettings {
            enabled: false,
            external_audience: crate::oof::ExternalAudience::All,
            internal_reply: None,
            external_reply: None,
            internal_body_type: 1,
            external_body_type: 1,
            start_time: None,
            end_time: None,
        }
    };

    // Map OOF settings to EWS XML. `Scheduled` describes the CONFIGURATION — an
    // OOF that is "set to Enabled for the time period defined by the Duration
    // element" ([MS-OXWOOF] §2.2.5.2) — so it is derived from whether a schedule
    // is stored, NOT from whether its start time happens to be in the future. A
    // stored schedule therefore stays `Scheduled` while the window is active and
    // after it has passed (the user can then disable it), instead of flipping to
    // `Enabled` (which claims OOF messages are being sent) or back to `Enabled`
    // once the window expired.
    let oof_state = if !settings.enabled {
        "Disabled"
    } else if settings.start_time.is_some() && settings.end_time.is_some() {
        "Scheduled"
    } else {
        "Enabled"
    };
    // Wire vocabulary per [MS-OXWOOF] §2.2.5.1: `None | Known | All`.
    let external_audience = match settings.external_audience {
        crate::oof::ExternalAudience::None => "None",
        crate::oof::ExternalAudience::KnownExternal => "Known",
        // `External` (external-only, no internal reply) still sends to every
        // external sender, which is the wire's `All`.
        crate::oof::ExternalAudience::External | crate::oof::ExternalAudience::All => "All",
    };

    // Duration: if start/end are set, include them; else use zeros (per stub).
    let (start_time, end_time) =
        if let (Some(start), Some(end)) = (settings.start_time, settings.end_time) {
            (format_ews_datetime(&start), format_ews_datetime(&end))
        } else {
            (
                "2000-01-01T00:00:00Z".to_string(),
                "2000-01-01T00:00:00Z".to_string(),
            )
        };

    // Replies: if OOF enabled and messages set, include them; else empty.
    let internal_reply = settings.internal_reply.as_deref().unwrap_or("");
    let external_reply = settings.external_reply.as_deref().unwrap_or("");

    // Build response.
    let inner = format!(
        r#"<m:GetUserOofSettingsResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessage ResponseClass="Success">
    <m:ResponseCode>NoError</m:ResponseCode>
  </m:ResponseMessage>
  <m:OofSettings>
    <t:OofState>{}</t:OofState>
    <t:ExternalAudience>{}</t:ExternalAudience>
    <t:Duration>
      <t:StartTime>{}</t:StartTime>
      <t:EndTime>{}</t:EndTime>
    </t:Duration>
    <t:InternalReply><t:Message>{}</t:Message></t:InternalReply>
    <t:ExternalReply><t:Message>{}</t:Message></t:ExternalReply>
  </m:OofSettings>
  <m:AllowExternalOof>true</m:AllowExternalOof>
</m:GetUserOofSettingsResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        oof_state,
        external_audience,
        start_time,
        end_time,
        xml_escape(internal_reply),
        xml_escape(external_reply)
    );
    soap_ok(inner)
}

/// The reply text of an OOF `InternalReply`/`ExternalReply` element.
///
/// [MS-OXWOOF] §2.2.3.2 models both as `ReplyBody`, whose string lives in a
/// `Message` child; a client may also put the text directly inside the element,
/// so both shapes are accepted.
fn oof_reply_text(xml: &str, tag: &[u8]) -> Option<String> {
    extract_first_tag_block(xml, tag)
        .and_then(|block| extract_first_tag_text(&block, b"Message"))
        .or_else(|| extract_first_tag_text(xml, tag))
}

async fn handle_set_user_oof_settings(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Parse the incoming OOF settings from the XML body.
    // We'll extract OofState, ExternalAudience, Duration (StartTime/EndTime), InternalReply, ExternalReply.

    // `OofState` ([MS-OXWOOF] §2.2.5.2) is Disabled | Enabled | Scheduled. A
    // `Scheduled` request previously fell through `eq_ignore_ascii_case("Enabled")`
    // as DISABLED and the manager removed the user's vacation script outright.
    let oof_state_text = extract_first_tag_text(body, b"OofState").unwrap_or_default();
    let scheduled = match oof_state_text.trim().to_ascii_lowercase().as_str() {
        "disabled" | "enabled" => false,
        "scheduled" => true,
        "" => {
            return set_user_oof_error_response(
                "ErrorInvalidRequest",
                "OofState is required (Disabled, Enabled or Scheduled)",
            );
        }
        other => {
            return set_user_oof_error_response(
                "ErrorInvalidRequest",
                &format!("Unknown OofState '{other}'"),
            );
        }
    };
    let enabled = !oof_state_text.trim().eq_ignore_ascii_case("Disabled");

    let external_audience_text = extract_first_tag_text(body, b"ExternalAudience")
        .map(|v| v.trim().to_lowercase())
        // An OMITTED `ExternalAudience` defaults to `None`, never `All`: sending
        // auto-replies to external senders is a privacy decision the user must
        // make explicitly.
        .unwrap_or_else(|| "none".to_string());
    // `t:ExternalAudience` is `None | Known | All` ([MS-OXWOOF] §2.2.5.1) — an
    // unrecognised token is a client error, never a silent "All" (which sends
    // external auto-replies the user never asked for). The `External`/
    // `KnownExternal` spellings are accepted because earlier gateway versions
    // rendered them, so a client echoing that response still round-trips.
    let external_audience = match external_audience_text.as_str() {
        "none" => crate::oof::ExternalAudience::None,
        "known" | "knownexternal" => crate::oof::ExternalAudience::KnownExternal,
        "all" | "external" => crate::oof::ExternalAudience::All,
        other => {
            return set_user_oof_error_response(
                "ErrorInvalidRequest",
                &format!("Unknown ExternalAudience '{other}'"),
            );
        }
    };

    // Duration
    let start_time = extract_first_tag_text(body, b"StartTime")
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let end_time = extract_first_tag_text(body, b"EndTime")
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    // `Duration` MUST be present for `Scheduled` ([MS-OXWOOF] §2.2.4);
    // a plain `Enabled` carries the 2000-01-01 sentinel and must not schedule.
    let (start_time, end_time) = if scheduled {
        // [MS-OXWOOF] §2.2.3.2.1 `ErrorInvalidScheduledOofDuration`: the
        // duration is required for `Scheduled`, its end must be after its
        // start, and its end must still be in the future.
        match (start_time, end_time) {
            (Some(start), Some(end)) if end > start && end > Utc::now() => (Some(start), Some(end)),
            _ => {
                return set_user_oof_error_response(
                    "ErrorInvalidScheduledOofDuration",
                    "The scheduled Out of Office duration is not valid.",
                );
            }
        }
    } else {
        (None, None)
    };

    // Replies. [MS-OXWOOF] §2.2.3.2 types both as `ReplyBody`, whose text lives
    // in a `Message` child — read that child first, falling back to the direct
    // text a client may still send.
    // [MS-OXWOOF] §3.1.4.2.3: `ErrorInvalidUserOofSettings` "Occurs when the
    // request is missing an internal or external reply". The ELEMENT must be
    // present — an empty `<t:InternalReply><t:Message/></t:InternalReply>` is a
    // legitimate cleared reply — so presence, not text, is what is checked.
    if extract_first_tag_block(body, b"InternalReply").is_none()
        || extract_first_tag_block(body, b"ExternalReply").is_none()
    {
        return set_user_oof_error_response(
            "ErrorInvalidUserOofSettings",
            "The request is missing an internal or external reply.",
        );
    }
    let internal_reply = oof_reply_text(body, b"InternalReply");
    let external_reply = oof_reply_text(body, b"ExternalReply");

    // Prevent timestamps containing only zeros if OOF disabled? We'll just store as-is.
    let settings = crate::oof::OofSettings {
        enabled,
        external_audience,
        internal_reply,
        external_reply,
        // EWS `ReplyBody` is plain text ([MS-OXWOOF] §2.2.3.2); the HTML
        // representation arrives only through the EAS `BodyType` wire element.
        internal_body_type: 1,
        external_body_type: 1,
        start_time,
        end_time,
    };

    // Apply OOF settings. A failure must NOT be reported as
    // `ResponseClass="Success"`: the client would believe its auto-reply is
    // active while the backend still holds the old settings.
    let Some(oof_mgr) = state.oof_manager.as_ref() else {
        return set_user_oof_error_response(
            "ErrorNotSupported",
            "Out-of-office settings are not available on this server",
        );
    };
    if let Err(e) = oof_mgr
        .set_oof_settings(&auth.username, &auth.password, settings)
        .await
    {
        tracing::warn!(target: "ews", user = %auth.username, error = %e, "Failed to set OOF settings");
        return set_user_oof_error_response(
            "ErrorInternalServerError",
            "Failed to store the out-of-office settings",
        );
    }

    // `SetUserOofSettingsResponse` carries a `ResponseMessage` and nothing
    // else ([MS-OXWOOF] §3.1.4.2.3.1): a client reads the settings back with
    // GetUserOofSettings, so echoing an off-schema `<m:OofSettings>` block here
    // adds nothing and could contradict what the backend actually stored.
    let inner = format!(
        r#"<m:SetUserOofSettingsResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessage ResponseClass="Success">
    <m:ResponseCode>NoError</m:ResponseCode>
  </m:ResponseMessage>
</m:SetUserOofSettingsResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

async fn handle_get_service_configuration(state: &Arc<AppState>) -> Response {
    let domain = &state.cfg.mail_domain;
    if domain.is_empty() {
        return soap_fault(
            "ErrorInternalServerError",
            "Mail domain not configured",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    };
    let domain_escaped = xml_escape(domain);
    let inner = format!(
        r#"<m:GetServiceConfigurationResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:GetServiceConfigurationResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
<m:MailTipsConfiguration>
<t:MailTipsEnabled>true</t:MailTipsEnabled>
<t:MaxRecipientsPerCallRequest>100</t:MaxRecipientsPerCallRequest>
<t:MaxMessageSize>104857600</t:MaxMessageSize>
<t:LargeAudienceThreshold>100</t:LargeAudienceThreshold>
<t:ShowExternalRecipientCount>true</t:ShowExternalRecipientCount>
<t:InternalDomains>
<t:SMPTDomain>
<t:DomainName>{domain_escaped}</t:DomainName>
</t:SMPTDomain>
</t:InternalDomains>
<t:MaxMailTipsCallsPerCallRequest>100</t:MaxMailTipsCallsPerCallRequest>
</m:MailTipsConfiguration>
</m:GetServiceConfigurationResponseMessage>
</m:ResponseMessages>
</m:GetServiceConfigurationResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

async fn handle_get_server_time_zones(body: &str) -> Response {
    // [MS-OXWSGTZ] §3.1.4.1.3.3: `ReturnFullTimeZoneData` (optional, default
    // "complete information is returned") selects between the full
    // Periods/TransitionsGroups/Transitions definition and the bare
    // Id/Name attributes; an optional `t:Ids` list restricts the response to
    // the requested identifiers — unrecognized ids are silently skipped, not
    // errors.
    let full = !get_server_time_zones_wants_names_only(body);
    let requested = get_server_time_zones_requested_ids(body);
    let definitions = match requested {
        None => {
            if full {
                &*TIMEZONE_DEFINITIONS_FULL
            } else {
                &*TIMEZONE_DEFINITIONS_NAMES
            }
        }
        Some(ids) => &render_timezone_definitions_for_ids(&ids, full),
    };
    let inner = format!(
        r#"<m:GetServerTimeZonesResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:GetServerTimeZonesResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
<m:TimeZoneDefinitions>{}</m:TimeZoneDefinitions>
</m:GetServerTimeZonesResponseMessage>
</m:ResponseMessages>
</m:GetServerTimeZonesResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, definitions
    );
    soap_ok(inner)
}

/// True when the request's `GetServerTimeZones` element carries
/// `ReturnFullTimeZoneData="false"` (names/ids only). The attribute is an
/// `xs:boolean` ([MS-OXWSGTZ] §3.1.4.1.3.3), whose lexical false forms are
/// `false` and `0` — parsed as a real XML attribute so whitespace around the
/// `=`, either quote style, and entity-encoded values all behave; absence of
/// the attribute means full data (the spec's default). Bodies that are not
/// namespace-resolvable XML (roxmltree rejects undeclared prefixes) keep the
/// lenient literal scan — recognizing the same two lexical false forms in
/// both quote styles — rather than guessing full data from a parse failure.
fn get_server_time_zones_wants_names_only(body: &str) -> bool {
    if let Ok(doc) = roxmltree::Document::parse(body) {
        return doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "GetServerTimeZones")
            .any(|node| {
                node.attributes().any(|attr| {
                    attr.name() == "ReturnFullTimeZoneData" && is_xs_boolean_false(attr.value())
                })
            });
    }
    ["\"", "'"]
        .iter()
        .any(|q| body.contains(&format!("ReturnFullTimeZoneData={q}false{q}")))
        || ["\"", "'"]
            .iter()
            .any(|q| body.contains(&format!("ReturnFullTimeZoneData={q}0{q}")))
}

/// The `xs:boolean` lexical false forms ([XMLSCHEMA2] §3.2.2.2): `false` and
/// `0`, after whitespace collapse. Matching the value space exactly — not
/// case-insensitively — keeps invalid spellings on the full-data default.
fn is_xs_boolean_false(value: &str) -> bool {
    matches!(value.trim(), "false" | "0")
}

/// Full `xs:boolean` value space: `true`/`1` → `Some(true)`, `false`/`0` →
/// `Some(false)`, anything else → `None` (an invalid lexical form, which the
/// caller must reject rather than coerce to a default).
fn parse_xs_boolean(value: &str) -> Option<bool> {
    match value.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// The `t:Ids`/`t:Id` list of a GetServerTimeZones request, in request order
/// ([MS-OXWSGTZ] §3.1.4.1.3.3). `None` when the request carries no `Ids`
/// element (all zones requested).
fn get_server_time_zones_requested_ids(body: &str) -> Option<Vec<String>> {
    let doc = roxmltree::Document::parse(body).ok()?;
    let ids = doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Ids")
        .flat_map(|ids| ids.descendants())
        .filter(|n| n.is_element() && n.tag_name().name() == "Id")
        .filter_map(|n| n.text().map(|s| s.to_string()))
        .collect::<Vec<_>>();
    (!ids.is_empty()).then_some(ids)
}

static TIMEZONE_DEFINITIONS_FULL: LazyLock<String> =
    LazyLock::new(|| render_timezone_definitions(true));
static TIMEZONE_DEFINITIONS_NAMES: LazyLock<String> =
    LazyLock::new(|| render_timezone_definitions(false));

/// Render the full set of `t:TimeZoneDefinition` elements the gateway serves,
/// one per `windows-timezones` variant ([MS-OXWSGTZ] §2.2.4.12). `full`
/// selects between the complete definition (Periods + TransitionsGroups +
/// Transitions, the shape of the spec's §4 example) and the bare
/// Id/Name attribute form a `ReturnFullTimeZoneData="false"` request gets.
fn render_timezone_definitions(full: bool) -> String {
    use strum::IntoEnumIterator;
    use windows_timezones::WindowsTimezone;

    let mut result = String::with_capacity(WindowsTimezone::iter().count() * 480);
    for variant in WindowsTimezone::iter() {
        render_one_timezone_definition(&mut result, variant, full);
    }
    result
}

/// The `t:Ids`-filtered variant: only the requested ids, in request order;
/// unrecognized ids are silently dropped ([MS-OXWSGTZ] §3.1.4.1.3.3: "the
/// server does not return any information for the unrecognized identifier
/// and does not report an error").
fn render_timezone_definitions_for_ids(ids: &[String], full: bool) -> String {
    use strum::IntoEnumIterator;
    use windows_timezones::WindowsTimezone;

    let mut result = String::with_capacity(ids.len() * 480);
    for id in ids {
        let Some(variant) =
            WindowsTimezone::iter().find(|v| v.name().eq_ignore_ascii_case(id.trim()))
        else {
            continue;
        };
        render_one_timezone_definition(&mut result, variant, full);
    }
    result
}

fn render_one_timezone_definition(
    out: &mut String,
    variant: windows_timezones::WindowsTimezone,
    full: bool,
) {
    let id = variant.name();
    // The Windows display name ("(UTC-09:00) Alaska") is the `Name` Exchange
    // itself serves — Outlook renders it directly in the timezone picker.
    let name = variant.description();
    let _ = write!(
        out,
        r#"<t:TimeZoneDefinition Id="{}" Name="{}">"#,
        xml_escape(id),
        xml_escape(name)
    );
    if !full {
        out.push_str("</t:TimeZoneDefinition>");
        return;
    }

    // Full definition: derive the Period/TransitionsGroup/Transitions shape
    // from the same sampled TZI parameters the EAS blob and VTIMEZONE
    // synthesis use, so every transport describes identical boundaries.
    let Some(params) = crate::timezone::iana_to_windows_params(variant.tzdb_id()) else {
        // No derivable rules (fixed Etc-style zone): attribute-only is the
        // schema-valid minimal TimeZoneDefinition.
        out.push_str("</t:TimeZoneDefinition>");
        return;
    };
    let (bias, _std_name, _dst_name, std_blob, dst_blob, _std_bias, _dst_bias) = params;
    let std_rule = crate::timezone::tzi_rule_from_blob(&std_blob);
    let dst_rule = crate::timezone::tzi_rule_from_blob(&dst_blob);
    let std_period_id = format!("trule:Microsoft/Registry/{id}/Standard");
    let dst_period_id = format!("trule:Microsoft/Registry/{id}/Daylight");
    let has_dst = !dst_rule.is_zeroed();

    out.push_str("<t:Periods>");
    let _ = write!(
        out,
        r#"<t:Period Bias="{}" Name="Standard" Id="{}"/>"#,
        windows_bias_duration(bias),
        xml_escape(&std_period_id)
    );
    if has_dst {
        let _ = write!(
            out,
            r#"<t:Period Bias="{}" Name="Daylight" Id="{}"/>"#,
            windows_bias_duration(bias + _dst_bias),
            xml_escape(&dst_period_id)
        );
    }
    out.push_str("</t:Periods><t:TransitionsGroups><t:TransitionsGroup Id=\"0\">");
    if has_dst {
        out.push_str(&recurring_day_transition_xml(&dst_period_id, dst_rule));
        out.push_str(&recurring_day_transition_xml(&std_period_id, std_rule));
    } else {
        let _ = write!(
            out,
            r#"<t:Transition><t:To Kind="Period">{}</t:To></t:Transition>"#,
            xml_escape(&std_period_id)
        );
    }
    out.push_str("</t:TransitionsGroup></t:TransitionsGroups><t:Transitions>");
    out.push_str(r#"<t:Transition><t:To Kind="Group">0</t:To></t:Transition>"#);
    out.push_str("</t:Transitions></t:TimeZoneDefinition>");
}

/// Encode a Windows bias (minutes, positive = west of UTC) as the `xs:duration`
/// `t:Period/@Bias` value, matching the [MS-OXWSGTZ] §4 example's sign
/// convention (Alaska standard, UTC-9, is `Bias="PT9H"`).
fn windows_bias_duration(bias: i32) -> String {
    let sign = if bias < 0 { "-" } else { "" };
    let abs = bias.unsigned_abs();
    let hours = abs / 60;
    let minutes = abs % 60;
    if minutes == 0 {
        format!("{sign}PT{hours}H")
    } else {
        format!("{sign}PT{hours}H{minutes}M")
    }
}

/// `t:RecurringDayTransition` XML for one annual transition rule. The
/// `TimeOffset` is the transition's wall-clock time in the phase being left
/// ([MS-OXWSGTZ] §2.2.4.10), i.e. the same hour the TZI `SYSTEMTIME` carries.
fn recurring_day_transition_xml(period_id: &str, rule: crate::timezone::TziSystemTime) -> String {
    let weekday = match rule.day_of_week {
        0 => "Sunday",
        1 => "Monday",
        2 => "Tuesday",
        3 => "Wednesday",
        4 => "Thursday",
        5 => "Friday",
        6 => "Saturday",
        _ => "Sunday",
    };
    // TZI `wDay` 5 selects the LAST occurrence of the weekday; the EWS
    // `Occurrence` element spells that as -1.
    let occurrence = if rule.day == 5 { -1 } else { rule.day as i32 };
    let mut offset = format!("PT{}H", rule.hour);
    if rule.minute != 0 {
        let _ = write!(offset, "{}M", rule.minute);
    }
    format!(
        r#"<t:RecurringDayTransition><t:To Kind="Period">{}</t:To><t:TimeOffset>{}</t:TimeOffset><t:Month>{}</t:Month><t:DayOfWeek>{}</t:DayOfWeek><t:Occurrence>{}</t:Occurrence></t:RecurringDayTransition>"#,
        xml_escape(period_id),
        offset,
        rule.month,
        weekday,
        occurrence
    )
}
async fn handle_get_folder_info() -> Response {
    let inner = format!(
        r#"<m:GetFolderInfoResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessages>
    <m:GetFolderInfoResponseMessage ResponseClass="Success">
      <m:ResponseCode>NoError</m:ResponseCode>
    </m:GetFolderInfoResponseMessage>
  </m:ResponseMessages>
</m:GetFolderInfoResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

async fn handle_get_mail_tips(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    // MS-OXWSTIPS / GetMailTips §3.1.4.1 — the request carries one or more
    // `<t:Mailbox>` recipients (each with an `<t:EmailAddress>`). The response
    // must contain one `MailTips` entry per recipient, whose `OutOfOffice`
    // block surfaces that recipient mailbox's real OOF reply. This is read from
    // the same Sieve OOF manager `GetUserOofSettings`/`SetUserOofSettings` use
    // (`state.oof_manager`), so a mailbox that enabled OOF now shows its
    // message here instead of the previous always-empty stub.
    //
    // When no OOF manager is configured (or a lookup fails), the recipient is
    // reported with an empty `OutOfOffice` reply — the spec-compliant
    // "not currently sending OOF" shape — rather than a hard error, matching
    // the gateway's OOF-disabled posture.
    // Scope to `Recipients` so the sender's `SendingAs` address is not emitted
    // as an extra `MailTips` entry.
    let recipients = extract_recipient_email_addresses(body);
    let recipients: Vec<String> = if recipients.is_empty() {
        // The requester's own mailbox is the default when the client omits an
        // explicit recipient list (Outlook sends an explicit list, but tolerate
        // an absent one the same way the legacy stub did).
        vec![auth.username.clone()]
    } else {
        recipients
    };

    let mut tips_xml = String::new();
    for recipient in recipients {
        let owner = crate::util::normalize_email(&recipient);
        // A mailbox owner's OOF is read with THAT user's own credentials, so
        // only the caller's own mailbox can be queried here. Reporting another
        // user as "not sending OOF" is the spec-compliant empty shape and
        // avoids cross-account access (AUDIT.md §3).
        let is_self = owner == crate::util::normalize_email(&auth.username);
        let (oofing, reply_message) = match &state.oof_manager {
            Some(oof_mgr) if is_self => {
                match oof_mgr.get_oof_settings(&owner, &auth.password).await {
                    Ok(settings) => (
                        settings.enabled,
                        settings
                            .external_reply
                            .or(settings.internal_reply)
                            .unwrap_or_default(),
                    ),
                    Err(e) => {
                        tracing::warn!(target: "ews", recipient = %owner, error = %e, "GetMailTips OOF lookup failed");
                        (false, String::new())
                    }
                }
            }
            _ => (false, String::new()),
        };

        let oof_block = if oofing {
            format!(
                "<t:OutOfOffice><t:ReplyBody><t:Message>{}</t:Message></t:ReplyBody></t:OutOfOffice>",
                xml_escape(&reply_message)
            )
        } else {
            // An empty ReplyBody (no <t:Message>) is the "no OOF" shape.
            "<t:OutOfOffice><t:ReplyBody/></t:OutOfOffice>".to_string()
        };

        let _ = write!(
            tips_xml,
            "<m:MailTips><t:RecipientAddress><t:EmailAddress>{}</t:EmailAddress></t:RecipientAddress>{}</m:MailTips>",
            xml_escape(&recipient),
            oof_block
        );
    }

    let inner = format!(
        r#"<m:GetMailTipsResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessages>
    <m:MailTipsResponseMessage ResponseClass="Success">
      <m:ResponseCode>NoError</m:ResponseCode>
      {}
    </m:MailTipsResponseMessage>
  </m:ResponseMessages>
</m:GetMailTipsResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, tips_xml
    );
    soap_ok(inner)
}

/// Render the child fields of a `PersonaType` (MS-OXWSPERS §2.2.4.19) for a
/// directory `Contact`. The caller wraps these fields in the appropriate
/// `Persona` element (`<t:Persona>` for `FindPeople`'s `ArrayOfPeopleType`,
/// `<m:Persona>` for `GetPersona`), since the two operations place the same
/// `PersonaType` content under a different element/namespace.
///
/// The `PersonaId` is deterministic — the contact's SMTP address — so a
/// follow-up `GetPersona` (which supplies a `PersonaId` from an earlier
/// `FindPeople`/`ResolveNames`) can round-trip back to the same entry via the
/// JMAP directory. `ChangeKey` is a stable placeholder (the directory has no
/// per-entry version).
fn persona_fields_from_contact(contact: &Contact) -> String {
    format!(
        r#"<t:PersonaId Id="{}" ChangeKey="01"/><t:PersonaType>Person</t:PersonaType><t:DisplayName>{}</t:DisplayName><t:EmailAddress><t:EmailAddress>{}</t:EmailAddress><t:RoutingType>SMTP</t:RoutingType><t:MailboxType>Mailbox</t:MailboxType></t:EmailAddress>"#,
        xml_escape(&contact.email),
        xml_escape(&contact.display_name),
        xml_escape(&contact.email),
    )
}

async fn handle_find_people(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    // `QueryString` drives find-people search (MS-OXWSPERS §3.1.4.1.3.1);
    // Outlook for Windows and Outlook Android both send it for GAL browse and
    // recipient/People lookup. Empty/absent means "return all" (directory
    // browse). With no directory configured, degrade to a single-person
    // self persona (the directory-less Exchange look-alike behaviour).
    let query = extract_first_tag_text(body, b"QueryString").unwrap_or_default();

    // `IndexedPageItemView` is a required element of `FindPeopleType`
    // (MS-OXWSPERS §3.1.4.1.3.1) and carries the paging window as attributes
    // (`Offset`/`BasePoint` from the start of the result, `MaxEntriesReturned`
    // per page). The directory snapshot is loaded once and sliced client-side so
    // later pages are retrievable.
    let offset = extract_first_attr(body, b"IndexedPageItemView", b"Offset")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let max_entries = extract_first_attr(body, b"IndexedPageItemView", b"MaxEntriesReturned")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(100)
        .max(1);

    let Some(dir) = &state.directory else {
        // Directory not configured: serve only the authenticated caller's own
        // persona so People search still resolves "self" without inventing
        // identities that do not exist in the back-end. A non-zero offset
        // yields an empty page (there is exactly one entry).
        if offset > 0 {
            return soap_ok(format!(
                r#"<m:FindPeopleResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindPeopleResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:People/><m:TotalNumberOfPeopleInView>1</m:TotalNumberOfPeopleInView><m:FirstMatchingRowIndex>{}</m:FirstMatchingRowIndex><m:FirstLoadedRowIndex>{}</m:FirstLoadedRowIndex></m:FindPeopleResponseMessage></m:ResponseMessages></m:FindPeopleResponse>"#,
                EWS_MSG_NS,
                EWS_TYPE_NS,
                offset + 1,
                offset + 1,
            ));
        }
        let self_contact = Contact {
            display_name: auth.username.clone(),
            email: auth.username.clone(),
            title: None,
            office: None,
            phone: None,
            department: None,
            company: None,
            last_modified: None,
        };
        let inner = format!(
            r#"<m:FindPeopleResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindPeopleResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:People><t:Persona>{}</t:Persona></m:People><m:TotalNumberOfPeopleInView>1</m:TotalNumberOfPeopleInView><m:FirstMatchingRowIndex>1</m:FirstMatchingRowIndex><m:FirstLoadedRowIndex>1</m:FirstLoadedRowIndex></m:FindPeopleResponseMessage></m:ResponseMessages></m:FindPeopleResponse>"#,
            EWS_MSG_NS,
            EWS_TYPE_NS,
            persona_fields_from_contact(&self_contact),
        );
        return soap_ok(inner);
    };

    // An empty query and `*` both mean "match all" (mirrors the directory
    // `search_blocking` wildcard contract used by the OAB/NSPI download paths).
    // `limit = None` fetches the full (bounded) match set so paging can slice it
    // accurately and report the directory-wide total.
    let effective_query = if query.is_empty() {
        "*".to_string()
    } else {
        query
    };
    let query_clone = effective_query.clone();
    let dir_clone = dir.clone();
    let search_result =
        match tokio::task::spawn_blocking(move || dir_clone.search_blocking(&query_clone, None))
            .await
        {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => {
                tracing::warn!(target: "ews", "Directory search error: {}", e);
                return soap_fault(
                    "ErrorDirectorySearch",
                    "Failed to search directory",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
            Err(e) => {
                tracing::error!(target: "ews", "Directory task join error: {}", e);
                return soap_fault(
                    "ErrorDirectorySearch",
                    "Directory search task failed",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

    // `total_estimate` is the directory-wide match count (bounded by the
    // directory's safety ceiling); slice the requested page from it.
    let total_in_view = search_result.total_estimate;
    let page = search_result.contacts.iter().skip(offset).take(max_entries);
    let mut people_xml = String::new();
    let mut page_count = 0usize;
    for contact in page {
        let _ = write!(
            people_xml,
            "<t:Persona>{}</t:Persona>",
            persona_fields_from_contact(contact)
        );
        page_count += 1;
    }

    // `FirstMatchingRowIndex`/`FirstLoadedRowIndex` are 1-based (MS-OXWSPERS
    // §3.1.4.1.3.3); 0 when the page is empty. Both equal the first row of the
    // requested page (offset is 0-based in the request, 1-based in the reply).
    let first_row = if page_count > 0 { offset + 1 } else { 0 };
    let inner = format!(
        r#"<m:FindPeopleResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:FindPeopleResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:People>{}</m:People><m:TotalNumberOfPeopleInView>{}</m:TotalNumberOfPeopleInView><m:FirstMatchingRowIndex>{}</m:FirstMatchingRowIndex><m:FirstLoadedRowIndex>{}</m:FirstLoadedRowIndex></m:FindPeopleResponseMessage></m:ResponseMessages></m:FindPeopleResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, people_xml, total_in_view, first_row, first_row,
    );
    soap_ok(inner)
}

/// Handle EWS GetConversationItems (MS-OXWSCONV §3.1.4.1).
///
/// Classic Outlook requests the contents of one or more conversations so the
/// message-list "Conversation" grouping can be expanded into its constituent
/// messages. The gateway's `FindItem` already surfaces each email's
/// `<t:ConversationId>` as the JMAP `threadId`, so a `ConversationId` in this
/// request is guaranteed to be a JMAP `threadId`. We resolve it with a JMAP
/// `Email/query` filtered on `threadId` (RFC 8621 §4.3), order the results
/// oldest-first, and render each message as a `ConversationNode`/`Items` entry
/// (MS-OXWSCONV §2.2.4.1) so the client can display the full thread.
/// The `FoldersToIgnore` ids of a `GetConversationItems` request
/// ([MS-OXWSCONV] §3.1.4.3.3.8), as `(is_distinguished, id)`.
fn parse_conversation_folders_to_ignore(body: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut depth: i32 = 0;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "FoldersToIgnore" => {
                depth += 1;
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "FoldersToIgnore" => {
                depth -= 1;
            }
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if depth > 0
                    && matches!(
                        e.name().local_name().as_ref(),
                        "FolderId" | "DistinguishedFolderId"
                    ) =>
            {
                let distinguished = e.name().local_name().as_ref() == "DistinguishedFolderId";
                for a in e.attributes().flatten() {
                    if a.key.local_name().as_ref() == "Id"
                        && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                    {
                        out.push((distinguished, v.into_owned()));
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// JMAP mailbox role for a mail folder, mirroring the EWS SyncFolderItems
/// mapping. Non-mail folders (Calendar/Contacts/…) have no role.
fn conversation_role_for(folder: DistinguishedFolder) -> Option<&'static str> {
    match folder {
        DistinguishedFolder::Inbox => Some("inbox"),
        DistinguishedFolder::SentItems => Some("sent"),
        DistinguishedFolder::Drafts => Some("drafts"),
        DistinguishedFolder::JunkEmail => Some("junk"),
        DistinguishedFolder::DeletedItems => Some("trash"),
        DistinguishedFolder::Outbox => Some("outbox"),
        _ => None,
    }
}

async fn handle_get_conversation_items(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::GetConversationItems,
                "ErrorInternalServerError",
                "JMAP client not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "GetConversationItems: failed to get JMAP account ID");
            return operation_error_response(
                &EwsAction::GetConversationItems,
                "ErrorInternalServerError",
                "Failed to get email account",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // Extract each conversation id (JMAP threadId) from the request's
    // `Conversation` list; a missing/invalid list is a client error per
    // MS-OXWSCONV (the Conversations element is required).
    let conversation_ids = extract_first_attrs(body, b"ConversationId", b"Id");
    if conversation_ids.is_empty() {
        return operation_error_response(
            &EwsAction::GetConversationItems,
            "ErrorInvalidIdMalformed",
            "GetConversationItems requires at least one ConversationId",
            StatusCode::BAD_REQUEST,
        );
    }

    // Honour the client's size cap; default to a bounded page when absent.
    let max_items = extract_int(body, b"MaxItemsToReturn", 100).clamp(1, 512);

    // `FoldersToIgnore` ([MS-OXWSCONV] §3.1.4.3.3.8) excludes nodes that live
    // ONLY in the named folders (Deleted Items, Junk, …). It is resolved to JMAP
    // mailbox ids HERE and applied BEFORE the page is truncated, so an ignored
    // message cannot consume the client's `MaxItemsToReturn` budget.
    let mut ignored_mailboxes: HashSet<String> = HashSet::new();
    let owner = owner_from_username(&auth.username);
    for (distinguished, raw) in parse_conversation_folders_to_ignore(body) {
        let folder = if distinguished {
            raw.parse::<DistinguishedFolder>().ok()
        } else {
            crate::ews_folders::resolve_folder_id(&raw, owner)
        };
        match folder.and_then(conversation_role_for) {
            Some(role) => match jmap
                .get_mailbox_ids_for_role(&account_id, role, &auth.username, &auth.password)
                .await
            {
                Ok(ids) => ignored_mailboxes.extend(ids),
                Err(e) => {
                    // Fail CLOSED: without the ignore set the response could
                    // include nodes the client asked to hide.
                    tracing::warn!(error = %e, role = role, "GetConversationItems: FoldersToIgnore role lookup failed");
                    return operation_error_response(
                        &EwsAction::GetConversationItems,
                        "ErrorServerBusy",
                        "Failed to resolve the folders to ignore",
                        StatusCode::SERVICE_UNAVAILABLE,
                    );
                }
            },
            // A non-distinguished id is one of this gateway's own folder
            // ServerIds, which for a mail folder IS its JMAP mailbox id.
            None if !distinguished => {
                ignored_mailboxes.insert(raw);
            }
            None => {}
        }
    }
    let ignored_mailboxes = ignored_mailboxes;

    // [MS-OXWSCONV] §3.1.4.3.4.1 `ConversationNodeSortOrder`: the gateway renders
    // a FLAT node list (one node per message), where tree order and date order
    // coincide, so each `Tree*` value maps to its `Date*` equivalent. The order
    // is applied BEFORE the page is truncated, or the client would receive the
    // wrong messages for a descending request.
    let sort_descending = match extract_first_tag_text(body, b"SortOrder")
        .as_deref()
        .map(str::trim)
    {
        None | Some("") | Some("TreeOrderAscending") | Some("DateOrderAscending") => false,
        Some("TreeOrderDescending") | Some("DateOrderDescending") => true,
        Some(other) => {
            return operation_error_response(
                &EwsAction::GetConversationItems,
                "ErrorInvalidRequest",
                &format!("Unsupported SortOrder: {other}"),
                StatusCode::BAD_REQUEST,
            );
        }
    };

    // One `GetConversationItemsResponseMessage` per requested conversation
    // (MS-OXWSCONV), so a failed thread query can be reported as an Error for
    // that conversation alone instead of being flattened into a successful
    // empty thread (which would silently lose the thread's messages).
    let mut resp_messages = String::new();
    for conversation_id in conversation_ids {
        let thread_id = conversation_id;
        // RFC 8621 §4.2: `Thread/get` is the standard way to enumerate a
        // conversation. `Email/query`'s `FilterCondition` (§4.4.1) has NO
        // thread selector, so filtering on `threadId` was ignored by a
        // conforming server and returned the whole mailbox.
        match jmap
            .get_thread(&account_id, &thread_id, &auth.username, &auth.password)
            .await
        {
            Ok(Some(ids)) => {
                match jmap
                    .get_emails(
                        &account_id,
                        &ids,
                        None,
                        &auth.username,
                        &auth.password,
                        true,
                    )
                    .await
                {
                    Ok(mut emails) => {
                        // Exclude messages that live ONLY in an ignored folder.
                        // A message also reachable from a visible folder stays
                        // (dropping it would hide content the client did not ask
                        // to hide). Budget-wise this runs BEFORE the truncation.
                        if !ignored_mailboxes.is_empty() {
                            emails.retain(|email| {
                                email.mailbox_ids.as_ref().is_none_or(|memberships| {
                                    memberships.iter().any(|(id, member)| {
                                        *member && !ignored_mailboxes.contains(id)
                                    })
                                })
                            });
                        }
                        // Apply the requested order, THEN honour the client's
                        // page size: truncating first would return the oldest
                        // messages of a descending request.
                        if sort_descending {
                            emails.sort_by(|a, b| b.received_at.cmp(&a.received_at));
                        } else {
                            emails.sort_by(|a, b| a.received_at.cmp(&b.received_at));
                        }
                        emails.truncate(max_items);
                        let mut nodes_xml = String::new();
                        for email in &emails {
                            let server_id = crate::email::email_server_id_from_jmap_id(
                                email.id.as_deref().unwrap_or_default(),
                            );
                            let change_key = server_id.clone();
                            let internet_message_id = email
                                .message_id
                                .as_deref()
                                .map(|m| xml_escape(m).into_owned())
                                .unwrap_or_default();
                            let parent_message_id = email
                                .in_reply_to
                                .as_ref()
                                .and_then(|v| v.first())
                                .map(|m| xml_escape(m).into_owned())
                                .unwrap_or_default();
                            // One node per message; the Items element carries the
                            // email rendered as an EWS Message (same shape as
                            // GetItem) so the client has subject, sender,
                            // received time and preview for the expanded thread.
                            let message_xml = crate::email::render_jmap_email_as_ews_message(
                                email,
                                &server_id,
                                &change_key,
                            );
                            let _ = write!(
                                nodes_xml,
                                r#"<t:ConversationNode><t:InternetMessageId>{}</t:InternetMessageId><t:ParentInternetMessageId>{}</t:ParentInternetMessageId><t:Items>{}</t:Items></t:ConversationNode>"#,
                                internet_message_id, parent_message_id, message_xml
                            );
                        }
                        let _ = write!(
                            resp_messages,
                            // [MS-OXWSCONV] §3.1.4.3.3.6: the response message
                            // carries a DIRECT `Conversation` child
                            // (`t:ConversationResponseType`) — there is no
                            // `Conversations` wrapper element in the schema, and
                            // the type has NO `TotalConversationNodes` element
                            // (§3.1.4.3.3.5: ConversationId, SyncState,
                            // ConversationNodes only), so emitting one would be
                            // an unexpected element.
                            r#"<m:GetConversationItemsResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Conversation><t:ConversationId Id="{}" /><t:SyncState/><t:ConversationNodes>{}</t:ConversationNodes></m:Conversation></m:GetConversationItemsResponseMessage>"#,
                            xml_escape(&thread_id),
                            nodes_xml,
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            thread_id = %xml_escape(&thread_id),
                            "GetConversationItems: Email/get for the thread failed"
                        );
                    }
                }
            }
            // A CONFIRMED missing thread is a per-conversation
            // ErrorItemNotFound, not an empty success: an empty Success claims
            // the conversation exists with no items, which the client would
            // cache as an authoritative (empty) conversation.
            Ok(None) => {
                let _ = write!(
                    resp_messages,
                    r#"<m:GetConversationItemsResponseMessage ResponseClass="Error"><m:MessageText>The conversation no longer exists</m:MessageText><m:ResponseCode>ErrorItemNotFound</m:ResponseCode><m:DescriptiveLinkKey>0</m:DescriptiveLinkKey><m:Conversation><t:ConversationId Id="{}" /></m:Conversation></m:GetConversationItemsResponseMessage>"#,
                    xml_escape(&thread_id)
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    thread_id = %xml_escape(&thread_id),
                    "GetConversationItems: Thread/get failed"
                );
            }
        }
        // A failed lookup is not a whole-request failure: report an Error
        // message for THIS conversation and keep resolving the rest. An empty
        // Success would tell the client the thread has no messages.
        let _ = write!(
            resp_messages,
            r#"<m:GetConversationItemsResponseMessage ResponseClass="Error"><m:MessageText>Failed to load the conversation</m:MessageText><m:ResponseCode>ErrorServerBusy</m:ResponseCode><m:DescriptiveLinkKey>0</m:DescriptiveLinkKey><m:Conversation><t:ConversationId Id="{}" /></m:Conversation></m:GetConversationItemsResponseMessage>"#,
            xml_escape(&thread_id)
        );
        continue;
    }

    let inner = format!(
        r#"<m:GetConversationItemsResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessages>{}</m:ResponseMessages>
</m:GetConversationItemsResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, resp_messages
    );
    soap_ok(inner)
}
async fn handle_convert_id(auth: &AuthContext, body: &str) -> Response {
    // MS-OXWSCVTID / ConvertId §3.1.4.1 — translates item/folder ids between
    // Exchange id formats. The gateway's canonical evergreen id is the EWS
    // `Id` (with `ChangeKey`) it already serves on every other operation, so
    // the "conversion" is id-preserving: each source id is returned verbatim
    // under the destination format, never the caller's username (the previous
    // stub masked the real id with `auth.username`, silently corrupting any
    // client that used the result to re-address an item).
    //
    // The request carries `<m:SourceIds>` with one or more
    // `<t:AlternateId Id="…" Format="…" Mailbox="…"/>` entries (and
    // `AlternatePublicFolderId`/`AlternatePublicFolderItemId` variants), plus a
    // `DestinationFormat` *attribute* on the `<m:ConvertId>` root (MS-OXWSCVTID
    // §3.1.4.1.1.1). The gateway only ever produces EwsId-format ids, so the
    // destination format is acknowledged but the `Id` value is preserved
    // (Exchange ids are opaque; the client must not interpret their bytes).
    let source_ids: Vec<String> = extract_first_attrs(body, b"AlternateId", b"Id")
        .into_iter()
        .chain(extract_first_attrs(
            body,
            b"AlternatePublicFolderId",
            b"FolderId",
        ))
        .chain(extract_first_attrs(
            body,
            b"AlternatePublicFolderItemId",
            b"ItemId",
        ))
        .collect();

    // Determine the destination format from the `ConvertId` attribute (default
    // EwsId when absent or blank).
    let dest_format = extract_first_attr(body, b"ConvertId", b"DestinationFormat")
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| "EwsId".to_string());

    // An empty source set is a protocol error (MS-OXWSCVTID requires >= 1 id).
    if source_ids.is_empty() {
        return operation_error_response(
            &EwsAction::ConvertId,
            "ErrorInvalidIdMalformed",
            "ConvertId requires at least one source id",
            StatusCode::BAD_REQUEST,
        );
    }

    // MS-OXWSCVTID §3.1.4.1.2.2: one `ConvertIdResponseMessage` per converted
    // source id, each carrying a single `AlternateId` element (which has no
    // child elements). Wrapping them all inside one `<m:AlternateId>` (the
    // previous shape) produced a schema-invalid nested element that clients
    // reject.
    let mut response_messages = String::new();
    for id in source_ids {
        let _ = write!(
            response_messages,
            r#"<m:ConvertIdResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:AlternateId Id="{}" Format="{}" Mailbox="{}"/></m:ConvertIdResponseMessage>"#,
            xml_escape(&id),
            xml_escape(&dest_format),
            xml_escape(&auth.username)
        );
    }

    let inner = format!(
        r#"<m:ConvertIdResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages>{}</m:ResponseMessages></m:ConvertIdResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, response_messages
    );
    soap_ok(inner)
}

async fn handle_get_room_lists(state: &Arc<AppState>, auth: &AuthContext) -> Response {
    let room_manager = &state.room_manager;
    let owner = crate::util::normalize_email(&auth.username);
    match room_manager.get_room_lists(&owner).await {
        Ok(room_lists) => {
            let inner = render_get_room_lists_response(&room_lists);
            soap_ok(inner)
        }
        Err(e) => {
            tracing::error!(error = %e, "GetRoomLists failed");
            operation_error_response(
                &EwsAction::GetRoomLists,
                "ErrorInternalServerError",
                "An internal error occurred while fetching room lists",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    }
}

async fn handle_get_rooms(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let room_manager = &state.room_manager;
    let owner = crate::util::normalize_email(&auth.username);
    let rooms = if let Some(room_list_email) = parse_get_rooms_request(body) {
        room_manager
            .get_rooms_for_list(&owner, &room_list_email)
            .await
    } else {
        room_manager.get_all_rooms(&owner).await
    };
    match rooms {
        Ok(rooms) => {
            let inner = render_get_rooms_response(&rooms);
            soap_ok(inner)
        }
        Err(e) => {
            tracing::error!(error = %e, "GetRooms failed");
            operation_error_response(
                &EwsAction::GetRooms,
                "ErrorInternalServerError",
                "An internal error occurred while fetching rooms",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    }
}

async fn handle_get_delegate(state: &Arc<AppState>, auth: &AuthContext) -> Response {
    let handler = DelegateEwsHandler::new(state.storage.clone());
    let inner = handler.handle_get_delegate(&auth.username).await;
    soap_ok(inner)
}

async fn handle_add_delegate(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let handler = DelegateEwsHandler::new(state.storage.clone());
    let inner = handler.handle_add_delegate(&auth.username, body).await;
    soap_ok(inner)
}

async fn handle_remove_delegate(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let handler = DelegateEwsHandler::new(state.storage.clone());
    let inner = handler.handle_remove_delegate(&auth.username, body).await;
    soap_ok(inner)
}

async fn handle_update_delegate(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let handler = DelegateEwsHandler::new(state.storage.clone());
    let inner = handler.handle_update_delegate(&auth.username, body).await;
    soap_ok(inner)
}

/// The outcome of resolving a mailbox photo for one SMTP address.
enum UserPhotoLookup {
    Found {
        data: Vec<u8>,
        mime: String,
    },
    /// No photo is available: never stored, or an explicit tombstone clear.
    Absent,
    /// The contact-photo fallback could not be consulted. A client must retry
    /// rather than cache "no photo" ([MS-OXWSCORE] §2.2.5.1 `ErrorServerBusy`).
    BackendBusy,
}

/// Resolve the photo for `email` on behalf of the authenticated caller.
///
/// Shared by the SOAP `GetUserPhoto` operation ([MS-OXWSPHOTO] §3.1.4.1) and
/// the REST `GET …/s/GetUserPhoto` resource (§3.1.5.1.1) so both front doors
/// answer from the same store with the same lazy contact-photo seeding, the
/// same tombstone semantics and the same disclosure-free behaviour.
///
/// Stalwart exposes no avatar/photo object (audit §2d), so photos come from a
/// LOCAL opt-in store (`storage::user_photo`, keyed by normalized SMTP
/// address). Only photos an operator (or `SetUserPhoto`) explicitly persisted
/// are ever returned, and the lookup is keyed purely on the client-supplied
/// address string — it never consults the directory, so an authenticated
/// mailbox user cannot enumerate the Stalwart account set through it (the same
/// vector `autodiscover::resolve_user_display_name` guards, PR #1821).
async fn lookup_user_photo(
    state: &Arc<AppState>,
    auth: &AuthContext,
    email: &str,
) -> UserPhotoLookup {
    // Normalize exactly as every other owner-keyed store does, so a photo saved
    // for `User@Example.com` matches a request for `user@example.com`.
    let owner = crate::util::normalize_email(email);
    let requester = crate::util::normalize_email(&auth.username);
    match state.storage.get_user_photo(&owner).await {
        // A tombstone row (empty blob) records an EXPLICIT clear: the user
        // removed the photo, so the lazy contact-photo seed below must not
        // resurrect it.
        Ok(Some(row)) if row.data.is_empty() => UserPhotoLookup::Absent,
        Ok(Some(row)) => UserPhotoLookup::Found {
            data: row.data,
            mime: if row.content_type.is_empty() {
                "image/jpeg".to_string()
            } else {
                row.content_type
            },
        },
        Ok(None) => {
            // AUDIT.MD §28: lazily populate the store from the contact the
            // address belongs to, so a contact photo surfaces here without a
            // separate upload. The first hit caches it for later requests.
            match crate::contacts::resolve_contact_photo(
                state,
                &auth.username,
                auth.password.expose_secret(),
                &owner,
            )
            .await
            {
                Ok(Some((bytes, mime))) => {
                    // Only the owner may seed the shared store: a photo
                    // resolved from the REQUESTER's address book is that
                    // user's private contact data, so persisting it under the
                    // target address would publish it to every other user (and
                    // bypass the owner-only rule `SetUserPhoto` enforces).
                    // Other users still receive the photo, just uncached.
                    if owner == requester
                        && let Err(e) = state
                            .storage
                            .set_user_photo_if_absent(&owner, &bytes, &mime)
                            .await
                    {
                        tracing::warn!(
                            target: "ews",
                            owner = %owner,
                            error = %e,
                            "caching a contact-derived user photo failed"
                        );
                    }
                    UserPhotoLookup::Found { data: bytes, mime }
                }
                Ok(None) => UserPhotoLookup::Absent,
                Err(e) => {
                    tracing::warn!(
                        target: "ews",
                        owner = %owner,
                        error = %e,
                        "GetUserPhoto contact-photo lookup failed"
                    );
                    UserPhotoLookup::BackendBusy
                }
            }
        }
        Err(e) => {
            // A storage failure must not surface a sensitive internal error;
            // degrade to the "no photo" shape (Outlook falls back to initials).
            tracing::warn!(target: "ews", owner = %owner, error = %e, "GetUserPhoto storage lookup failed");
            UserPhotoLookup::Absent
        }
    }
}

/// A strong `ETag` for an image: the SHA-256 of its bytes in the quoted form
/// RFC 7232 §2.3 requires. It changes exactly when the image changes, which is
/// the [MS-OXWSPHOTO] §3.1.5 revalidation contract.
fn photo_etag(data: &[u8]) -> String {
    format!("\"{}\"", hex::encode(Sha256::digest(data)))
}

/// RFC 7232 §3.2 `If-None-Match` evaluation for a `GET`/`HEAD`: `*` matches any
/// current representation, a list may carry weak (`W/"…"`) and strong
/// validators, and the comparison itself is the weak one.
fn if_none_match_matches(raw: Option<&str>, etag: &str) -> bool {
    let Some(raw) = raw else { return false };
    let current = etag.strip_prefix("W/").unwrap_or(etag);
    raw.split(',').map(str::trim).any(|candidate| {
        if candidate == "*" {
            return true;
        }
        candidate.strip_prefix("W/").unwrap_or(candidate) == current
    })
}

/// Render the REST `GetUserPhoto` answer for an ALREADY-authenticated caller.
///
/// Split from the HTTP front door so the status/header contract of
/// [MS-OXWSPHOTO] §3.1.5 is testable without a live auth backend.
async fn user_photo_http_response(
    state: &Arc<AppState>,
    auth: &AuthContext,
    email: &str,
    if_none_match: Option<&str>,
) -> Response {
    // A malformed address is a syntax property of the request, not a directory
    // consult (§3.1.5: 400 for malformed syntax).
    if !is_valid_smtp_address(email) {
        return (StatusCode::BAD_REQUEST, "invalid email address").into_response();
    }
    match lookup_user_photo(state, auth, email).await {
        UserPhotoLookup::Found { data, mime } => {
            let etag = photo_etag(&data);
            if if_none_match_matches(if_none_match, &etag) {
                return (StatusCode::NOT_MODIFIED, [("ETag", etag)]).into_response();
            }
            (
                StatusCode::OK,
                [
                    ("Content-Type", mime),
                    ("ETag", etag),
                    // The image is private to the authenticated mailbox; the
                    // ETag makes a revalidation cheap, so no stale window.
                    ("Cache-Control", "private, max-age=0".to_string()),
                ],
                data,
            )
                .into_response()
        }
        // 404 for "no image" is also the answer for an address with no
        // mailbox, so the two are indistinguishable (no enumeration).
        UserPhotoLookup::Absent => StatusCode::NOT_FOUND.into_response(),
        UserPhotoLookup::BackendBusy => ews_backend_unavailable(),
    }
}

/// `[MS-OXWSPHOTO] §3.1.5.1.1` — the REST form of `GetUserPhoto`:
///
/// The `size` query parameter is ACCEPTED and ignored: the gateway stores one
/// image per address and returns it whole (a client scales it down), which is
/// what the SOAP `SizeRequested` handling already does.
///
/// `GET /EWS/Exchange.asmx/s/GetUserPhoto?email=<address>&size=<size code>`.
///
/// Autodiscover's `InternalPhotosUrl`/`ExternalPhotosUrl` settings point here
/// (`autodiscover::handle_autodiscover_soap`), so a client that follows them
/// receives the image bytes directly instead of a SOAP envelope. Status codes
/// are the §3.1.5 table: 200 with the image and an `ETag`, 304 when
/// `If-None-Match` matches that ETag, 400 for a malformed request, 401 without
/// credentials, 404 when no image is available.
///
/// `size` is a hint — an unavailable size returns the largest available photo
/// (§3.1.5.1.1) and the store holds one canonical image per owner — and the
/// `Accept` header is explicitly not processed by the server.
pub async fn handle_user_photo_http(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !state.cfg.forwarded_https_ok(&headers) {
        return (
            StatusCode::BAD_REQUEST,
            "This endpoint must be reached over https",
        )
            .into_response();
    }
    let mut auth = match parse_basic_auth(&headers) {
        Some(a) => a,
        None => return unauthorized(),
    };
    auth.username = canonicalize_username(&auth.username, &state.cfg.mail_domain);
    // A backend outage maps to a retryable 503 rather than a 401, so the
    // client does not discard the cached credential — AUDIT.md §17.
    match state
        .auth_verifier
        .verify_outcome(&auth.username, auth.password.expose_secret())
        .await
    {
        AuthOutcome::Verified => {}
        AuthOutcome::InvalidCredentials => {
            tracing::debug!(
                "GetUserPhoto (REST) authentication failed for user: {}",
                auth.username
            );
            return unauthorized();
        }
        AuthOutcome::BackendUnavailable => {
            tracing::warn!(
                "GetUserPhoto (REST) authentication backend unavailable for user: {}",
                auth.username
            );
            return ews_backend_unavailable();
        }
    }
    let email = params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("email"))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default();
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    user_photo_http_response(&state, &auth, &email, if_none_match).await
}

async fn handle_get_user_photo(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    // MS-OXWSPHOTO §3.1.4.1 — the client supplies the requested recipient email
    // and a `SizeRequested` (HR48x48/…/HR648x648).
    //
    // Every syntactically-valid recipient receives a `Success` response with
    // either `HasChanged=true` + base64 `PictureData` (photo stored) or
    // `HasChanged=false` + empty `PictureData` (no photo / no such address):
    // there is no `Success`/`ErrorNoSuchEmailAddress` split, so the operation
    // cannot be used to enumerate accounts (see `lookup_user_photo`).
    //
    // A malformed/empty address is still rejected with `ErrorInvalidSmtpAddress`
    // (a syntax property of the string, not a directory consult). The requested
    // `SizeRequested` is honoured as a hint only: a single canonical photo is
    // stored per owner and returned as-is (Outlook scales to fit).
    let email = extract_first_tag_text(body, b"Email")
        .or_else(|| extract_first_tag_text(body, b"EmailAddress"))
        .unwrap_or_default();
    let _size_requested = extract_first_tag_text(body, b"SizeRequested").unwrap_or_default();
    if !is_valid_smtp_address(&email) {
        return user_photo_error_response("GetUserPhoto", "ErrorInvalidSmtpAddress");
    }
    // `GetUserPhotoResponseMessageType` is the sequence `HasChanged`,
    // `PictureData`, `ContentType` ([MS-OXWSCONT] §3.1.4.7.3.2), all after the
    // response-status fields. `ContentType` is optional but is the ONLY way the
    // client learns how to render the bytes, so the stored MIME type is
    // reported when known.
    let (has_changed, picture_data, content_type) =
        match lookup_user_photo(state, auth, &email).await {
            UserPhotoLookup::Found { data, mime } => (true, STANDARD.encode(&data), Some(mime)),
            UserPhotoLookup::Absent => (false, String::new(), None),
            // A backend outage must not be reported as "no photo": the client
            // caches that answer. `ErrorServerBusy` is the retryable EWS
            // operation error ([MS-OXWSCORE] §2.2.5.1).
            UserPhotoLookup::BackendBusy => {
                return user_photo_error_response("GetUserPhoto", "ErrorServerBusy");
            }
        };

    let content_type_element = content_type
        .map(|mime: String| format!("\n<m:ContentType>{}</m:ContentType>", xml_escape(&mime)))
        .unwrap_or_default();
    let inner = format!(
        r#"<m:GetUserPhotoResponse xmlns:m="{}" xmlns:t="{}" ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
<m:HasChanged>{}</m:HasChanged>
<m:PictureData>{}</m:PictureData>{}
</m:GetUserPhotoResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        if has_changed { "true" } else { "false" },
        picture_data,
        content_type_element
    );
    soap_ok(inner)
}

/// MS-OXWSCONT §3.1.4.8 — `SetUserPhoto` adds a photo to a mailbox.
///
/// Stalwart has no avatar object, so the gateway persists the photo in its
/// local `user_photo` store keyed by the normalized SMTP address — the same
/// store `GetUserPhoto` serves (AUDIT.MD §28). `Content` is base64 (XML cannot
/// carry raw bytes); a `data:` URL prefix is tolerated. A malformed address or
/// empty/undecodable content is rejected with the EWS operation-error shape
/// (HTTP 200 + `ResponseClass="Error"`), never a SOAP fault.
async fn handle_set_user_photo(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    /// Largest photo accepted; a profile image far beyond this is abuse.
    const MAX_USER_PHOTO_BYTES: usize = 5 * 1024 * 1024;

    let email = extract_first_tag_text(body, b"Email").unwrap_or_default();
    if !is_valid_smtp_address(&email) {
        return user_photo_error_response("SetUserPhoto", "ErrorInvalidSmtpAddress");
    }
    // The store is keyed only by SMTP address, so restrict writes to the
    // authenticated mailbox: an authenticated user must not be able to
    // overwrite another address's photo.
    let owner = crate::util::normalize_email(&email);
    if owner != crate::util::normalize_email(&auth.username) {
        return user_photo_error_response("SetUserPhoto", "ErrorAccessDenied");
    }
    // An EXPLICIT empty `Content` clears the photo (the store is the only
    // avatar the gateway has, so removing it is the only way back to the
    // monogram). A MISSING element is a malformed request, not a removal.
    // `<m:Content/>` is the SELF-CLOSING spelling of the same empty element and
    // must clear too: `extract_first_tag_text` only tracks Start/End pairs, so
    // an `Event::Empty` element yields `None` there.
    let content = extract_first_tag_text(body, b"Content")
        .or_else(|| has_empty_element(body, b"Content").then(String::new));
    let Some(content) = content else {
        return user_photo_error_response("SetUserPhoto", "ErrorInvalidRequest");
    };
    if content.trim().is_empty() {
        // A tombstone, not a row delete: a delete would let the next
        // `GetUserPhoto` re-seed the photo from the owner's contact and undo
        // the clear.
        if let Err(e) = state.storage.clear_user_photo(&owner).await {
            tracing::warn!(target: "ews", owner = %owner, error = %e, "SetUserPhoto clear failed");
            return user_photo_error_response("SetUserPhoto", "ErrorInternalServerError");
        }
        return set_user_photo_ok();
    }
    let Some(bytes) = decode_photo_payload(&content) else {
        return user_photo_error_response("SetUserPhoto", "ErrorInvalidRequest");
    };
    if bytes.len() > MAX_USER_PHOTO_BYTES {
        return user_photo_error_response("SetUserPhoto", "ErrorInvalidRequest");
    }
    // `GetUserPhoto` reports this stored type back to the client, so a
    // non-image payload must not be stored: sniffing would label arbitrary
    // bytes `image/jpeg` and the client would try to render them.
    let Some(mime) = crate::contacts::detect_image_mime(&bytes) else {
        return user_photo_error_response("SetUserPhoto", "ErrorInvalidRequest");
    };
    // A signature alone is not an image: reject a payload that carries the
    // magic bytes but cannot be a complete raster (truncated / signature-only),
    // so it is never stored and reported back as a renderable photo.
    if !crate::contacts::validate_image_structure(&bytes) {
        return user_photo_error_response("SetUserPhoto", "ErrorInvalidRequest");
    }
    if let Err(e) = state.storage.set_user_photo(&owner, &bytes, mime).await {
        tracing::warn!(target: "ews", owner = %owner, error = %e, "SetUserPhoto storage write failed");
        return user_photo_error_response("SetUserPhoto", "ErrorInternalServerError");
    }
    set_user_photo_ok()
}

/// `SetUserPhoto` success shape (`[MS-OXWSCONT] §3.1.4.8`): a bare
/// `ResponseClass="Success"` message, no payload.
fn set_user_photo_ok() -> Response {
    let inner = format!(
        r#"<m:SetUserPhotoResponse xmlns:m="{}" xmlns:t="{}" ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
</m:SetUserPhotoResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

/// Decode a `SetUserPhoto` `Content` value: plain base64 or a `data:` URL,
/// with embedded whitespace tolerated.
fn decode_photo_payload(content: &str) -> Option<Vec<u8>> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let b64 = trimmed
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(',').map(|(_, data)| data))
        .unwrap_or(trimmed);
    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD
        .decode(cleaned)
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

/// EWS operation-error response for the photo operations (`GetUserPhoto` and
/// `SetUserPhoto` share this shape).
///
/// `[MS-OXWSCONT] §3.1.4.7.2.2`/`§3.1.4.8.2.2`: the SOAP body carries the
/// `<GetUserPhotoResponse>`/`<SetUserPhotoResponse>` element DIRECTLY (it IS the
/// response message type, an `m:BaseResponseMessageType`); there is no
/// `<ResponseMessages>` wrapper. The previous nested shape is not in the
/// schema, so a strict client could not read the error code.
fn user_photo_error_response(action: &str, code: &str) -> Response {
    direct_response_error(action, code, None, StatusCode::OK)
}

/// Render an operation whose response ELEMENT *is* the response message type
/// (`<m:{action}Response ResponseClass="Error">` with the status children
/// directly beneath it). `ResponseMessageType` orders `MessageText` before
/// `ResponseCode`, so the message is emitted first when present.
fn direct_response_error(
    action: &str,
    code: &str,
    message: Option<&str>,
    status: StatusCode,
) -> Response {
    let message_element = message
        .map(|m| format!("<m:MessageText>{}</m:MessageText>", xml_escape(m)))
        .unwrap_or_default();
    let inner = format!(
        r#"<m:{action}Response xmlns:m="{msg_ns}" xmlns:t="{type_ns}" ResponseClass="Error">
{message_element}<m:ResponseCode>{code}</m:ResponseCode>
</m:{action}Response>"#,
        action = action,
        msg_ns = EWS_MSG_NS,
        type_ns = EWS_TYPE_NS,
        code = code,
    );
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>{svi}</s:Header>
  <s:Body>{inner}</s:Body>
</s:Envelope>"#,
        svi = version::current().render_ews_header(EWS_TYPE_NS),
        inner = inner
    );
    ews_response(status, xml)
}

/// Disclosure-free SMTP address-syntax check: a single `@` separating two
/// non-empty local and domain parts, no whitespace, and a dot in the domain.
/// This validates the *form* of a client-supplied recipient (so a malformed
/// request yields `ErrorInvalidSmtpAddress` rather than a silent empty photo)
/// WITHOUT consulting any directory and WITHOUT disclosing whether the
/// address corresponds to a real Stalwart account.
fn is_valid_smtp_address(email: &str) -> bool {
    if email.is_empty() || email.len() > 320 {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if email.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    // A real SMTP domain carries a dot; reject the bare `user@localhost`-style
    // forms Outlook never legitimately sends for GAL resolution.
    domain.contains('.') && !local.contains('@')
}

/// Handle EWS MarkAsJunk (MS-OXWSJUNK §3.1.4.1).
///
/// Classic Outlook's "report as junk / block sender" moves the selected emails to
/// the Junk Email mailbox (and optionally adds the sender to the Blocked senders
/// list). The gateway performs the actual move via JMAP `Email/set` (moving the
/// messages into the `junk`-role mailbox), then returns the moved item ids in
/// `MovedItemIds` so the client can reconcile its view.
///
/// The blocked-sender list (`BlockedSenders`) is not persisted server-side (the
/// gateway has no Stalwart-side sender-block store); the move itself is the
/// user-visible, idempotent operation and is fully implemented. `IsJunk=false`
/// (report as *not* junk) moves the message back to Inbox.
async fn handle_mark_as_junk(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let item_ids = extract_first_attrs(body, b"ItemId", b"Id");
    if item_ids.is_empty() {
        return operation_error_response(
            &EwsAction::MarkAsJunk,
            "ErrorInvalidIdMalformed",
            "MarkAsJunk requires at least one ItemId",
            StatusCode::BAD_REQUEST,
        );
    }

    // `IsJunk` ([MS-OXCSPAM] §2.2.2.1, xs:boolean): true/1 → junk, false/0 →
    // not junk (move back to inbox). An invalid lexical form is rejected
    // instead of being coerced to `true`, which would silently move a message
    // the client asked to keep.
    let is_junk = match extract_first_attr(body, b"MarkAsJunk", b"IsJunk") {
        None => true,
        Some(v) => match parse_xs_boolean(&v) {
            Some(b) => b,
            None => {
                return operation_error_response(
                    &EwsAction::MarkAsJunk,
                    "ErrorInvalidRequest",
                    "IsJunk must be an xs:boolean (true, false, 1, 0)",
                    StatusCode::OK,
                );
            }
        },
    };
    // `MoveItem` ([MS-OXWSCORE] §3.1.4.1.3.2 `MarkAsJunkType`,
    // `use="required"`): false means classify only. The gateway has no
    // spam-classification store behind it — the mailbox move IS the
    // classification — so it cannot honour a classify-without-move request and
    // must say so instead of moving the message anyway. The attribute is
    // mandatory on the wire, so an ABSENT one is a malformed request and must
    // not move anything.
    if let Some(v) = extract_first_attr(body, b"MarkAsJunk", b"MoveItem") {
        match parse_xs_boolean(&v) {
            Some(true) => {}
            Some(false) => {
                return operation_error_response(
                    &EwsAction::MarkAsJunk,
                    "ErrorInvalidRequest",
                    "MarkAsJunk without MoveItem=true is not supported",
                    StatusCode::OK,
                );
            }
            None => {
                return operation_error_response(
                    &EwsAction::MarkAsJunk,
                    "ErrorInvalidRequest",
                    "MoveItem must be an xs:boolean (true, false, 1, 0)",
                    StatusCode::OK,
                );
            }
        }
    } else {
        return operation_error_response(
            &EwsAction::MarkAsJunk,
            "ErrorInvalidRequest",
            "MarkAsJunk requires the MoveItem attribute",
            StatusCode::OK,
        );
    }
    let target_role = if is_junk { "junk" } else { "inbox" };

    if !state.email_available() {
        return operation_error_response(
            &EwsAction::MarkAsJunk,
            "ErrorInvalidRequest",
            "Email operations are not enabled",
            StatusCode::FORBIDDEN,
        );
    }

    let jmap = match state.jmap_client.as_ref() {
        Some(j) => j,
        None => {
            return operation_error_response(
                &EwsAction::MarkAsJunk,
                "ErrorInternalServerError",
                "JMAP not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "MarkAsJunk: failed to get JMAP account ID");
            return operation_error_response(
                &EwsAction::MarkAsJunk,
                "ErrorInternalServerError",
                "Failed to get email account",
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };

    // One verdict PER REQUESTED ITEM, in request order. Recording into three
    // id-keyed vectors and looking an id up afterwards collapses duplicate ids
    // onto the FIRST attempt's outcome; the outcome is kept positionally so a
    // repeated id keeps its own result.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum JunkOutcome {
        Moved,
        Failed,
        Rejected,
    }
    let mut outcomes: Vec<JunkOutcome> = Vec::with_capacity(item_ids.len());
    for item_id in &item_ids {
        if !crate::email::is_email_server_id(item_id) {
            // EWS expects one response message per requested item; a silently
            // dropped id leaves the client waiting for a verdict on it.
            outcomes.push(JunkOutcome::Rejected);
            continue;
        }
        match crate::email::move_email_via_jmap(
            state,
            jmap,
            &account_id,
            item_id,
            target_role,
            None,
            &auth.username,
            &auth.password,
        )
        .await
        {
            Ok(_new_change_key) => outcomes.push(JunkOutcome::Moved),
            Err(e) => {
                tracing::warn!(error = %e, item_id = %item_id, "MarkAsJunk: failed to move email");
                outcomes.push(JunkOutcome::Failed);
            }
        }
    }

    // Build per-item responses, one MarkAsJunkResponseMessage per input item
    // in request order. A successful move reports its ItemId under MovedItemIds;
    // a transient backend failure reports a retryable server error (not
    // ErrorItemNotFound, which must mean a confirmed missing item), and a
    // rejected id reports the malformed-id error with NO MovedItemIds — nothing
    // was moved, so advertising a moved id would be a lie.
    let mut resp_messages = String::new();
    for (item_id, outcome) in item_ids.iter().zip(outcomes.iter()) {
        match outcome {
            JunkOutcome::Rejected => resp_messages.push_str(
                r#"<m:MarkAsJunkResponseMessage ResponseClass="Error"><m:MessageText>Only messages can be marked as junk.</m:MessageText><m:ResponseCode>ErrorInvalidIdMalformed</m:ResponseCode><m:DescriptiveLinkKey>0</m:DescriptiveLinkKey></m:MarkAsJunkResponseMessage>"#,
            ),
            JunkOutcome::Moved => {
                let _ = write!(
                    resp_messages,
                    r#"<m:MarkAsJunkResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
<m:MovedItemIds><t:ItemId Id="{}" ChangeKey="{}" /></m:MovedItemIds>
</m:MarkAsJunkResponseMessage>"#,
                    xml_escape(item_id),
                    xml_escape(item_id)
                );
            }
            JunkOutcome::Failed => resp_messages.push_str(
                r#"<m:MarkAsJunkResponseMessage ResponseClass="Error">
<m:MessageText>The item could not be moved.</m:MessageText>
<m:ResponseCode>ErrorServerBusy</m:ResponseCode>
<m:DescriptiveLinkKey>0</m:DescriptiveLinkKey>
</m:MarkAsJunkResponseMessage>"#,
            ),
        }
    }

    let inner = format!(
        r#"<m:MarkAsJunkResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>{}</m:ResponseMessages>
</m:MarkAsJunkResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, resp_messages
    );
    soap_ok(inner)
}

async fn handle_get_app_manifests() -> Response {
    let inner = format!(
        r#"<m:GetAppManifestsResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:GetAppManifestsResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
<m:Apps/>
</m:GetAppManifestsResponseMessage>
</m:ResponseMessages>
</m:GetAppManifestsResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

async fn handle_get_app_marketplace_url() -> Response {
    let inner = format!(
        r#"<m:GetAppMarketplaceUrlResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:GetAppMarketplaceUrlResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
<m:AppMarketplaceUrl/>
</m:GetAppMarketplaceUrlResponseMessage>
</m:ResponseMessages>
</m:GetAppMarketplaceUrlResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

async fn handle_install_app() -> Response {
    let inner = format!(
        r#"<m:InstallAppResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:InstallAppResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
</m:InstallAppResponseMessage>
</m:ResponseMessages>
</m:InstallAppResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

async fn handle_uninstall_app() -> Response {
    let inner = format!(
        r#"<m:UninstallAppResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:UninstallAppResponseMessage ResponseClass="Success">
<m:ResponseCode>NoError</m:ResponseCode>
</m:UninstallAppResponseMessage>
</m:ResponseMessages>
</m:UninstallAppResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}

/// Handle EWS GetClientAccessToken (MS-OXWSCORE §3.1.4.35).
///
/// Lets a mail app/extension obtain a scoped token for a *different* service
/// (e.g. an Outlook add-in's `CallerIdentity` or `ExtensionCallback`). The
/// request carries one or more `<t:TokenRequests><t:TokenRequest>` entries with
/// an `Id`, `TokenType`, and (for `CallerIdentity`) a `ExtensionId`.
///
/// The gateway does not broker tokens on behalf of any third-party identity
/// provider, so it cannot mint a real `TokenValue`. An empty `TokenValue`
/// inside a Success response is worse than an error: the client treats the
/// blank string as a token it holds. The operation therefore answers
/// `ResponseClass="Error"` with `ErrorNotSupported`, and the client falls back
/// to its own credentials.
async fn handle_get_client_access_token(
    _state: &Arc<AppState>,
    _auth: &AuthContext,
    _body: &str,
) -> Response {
    // The gateway has no token-issuing service behind it. Answering Success
    // with an EMPTY `<t:TokenValue/>` told the client it held a token that
    // grants nothing; a per-request Error is the honest answer (the client then
    // falls back to its own credentials).
    let inner = format!(
        r#"<m:GetClientAccessTokenResponse xmlns:m="{}" xmlns:t="{}">
<m:ResponseMessages>
<m:GetClientAccessTokenResponseMessage ResponseClass="Error">
<m:MessageText>Client access tokens are not supported</m:MessageText>
<m:ResponseCode>ErrorNotSupported</m:ResponseCode>
<m:DescriptiveLinkKey>0</m:DescriptiveLinkKey>
</m:GetClientAccessTokenResponseMessage>
</m:ResponseMessages>
</m:GetClientAccessTokenResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS
    );
    soap_ok(inner)
}
/// Compute the next occurrence start time for a calendar item, honouring its
/// recurrence (RRULE + EXDATE). Non-recurring items return their own `start`.
///
/// Recurrence expansion uses the `rrule` crate's `RRuleSet` (which parses the
/// standard `DTSTART`/`RRULE`/`EXDATE` iCalendar block). On parse failure we
/// fall back to the base `start` rather than dropping the reminder, so a
/// malformed (but still stored) event does not silently lose its reminder.
fn next_occurrence_start(
    item: &crate::calendar::CalendarItem,
    search_from: chrono::DateTime<Utc>,
) -> Option<chrono::DateTime<Utc>> {
    let start_utc = item.start;
    let Some(rrule) = item.rrule.as_deref() else {
        return Some(start_utc);
    };
    if rrule.trim().is_empty() {
        return Some(start_utc);
    }

    // The rrule crate only accepts the *basic* iCalendar date-time form
    // (`YYYYMMDDTHHMMSSZ`) for DTSTART/EXDATE, so format accordingly (format_ews
    // uses the extended YYYY-MM-DDTHH:MM:SSZ form which the parser rejects).
    let mut block = String::from("DTSTART:");
    let _ = write!(block, "{}", start_utc.format("%Y%m%dT%H%M%SZ"));
    block.push_str("\nRRULE:");
    block.push_str(rrule);
    for ex in &item.exdates {
        block.push_str("\nEXDATE:");
        let _ = write!(block, "{}", ex.format("%Y%m%dT%H%M%SZ"));
    }

    let parsed: Option<rrule::RRuleSet> = block.parse().ok();
    let Some(set) = parsed else {
        // An uninterpretable rule must not drop the reminder: fall back to the
        // event's own start (the pre-existing fail-open behaviour).
        return Some(start_utc);
    };

    // The rrule crate's `Tz` wrapper is not a `chrono::TimeZone`, so building a
    // `DateTime<rrule::Tz>` for `RRuleSet::after` is awkward from `DateTime<Utc>`.
    // Instead iterate occurrences in ascending order and pick the first one that
    // is still at/after `search_from`. The iterator respects COUNT/UNTIL/EXDATE
    // and terminates; the `.take()` bound is a defence against a pathological
    // unbounded rule producing an unmanageable walk. `None` when the series has
    // no occurrence at/after `search_from` (fully elapsed).
    set.into_iter()
        .take(100_000)
        .map(|d| d.with_timezone(&Utc))
        .find(|d| *d >= search_from)
}

/// Handle EWS GetReminders (MS-OXWSRMND §3.1.4.1).
///
/// Reads the authenticated user's calendar events, keeps those that carry a
/// reminder (`ReminderMinutesBeforeStart`), computes each reminder's due time
/// (start — lead time, next occurrence for recurring events), and renders every
/// due/upcoming reminder within the requested window as an EWS `<t:Reminder>`.
async fn handle_get_reminders(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let now = chrono::Utc::now();
    let (window_start, window_end) = parse_reminder_window(body, now);

    let owner = owner_from_username(&auth.username);
    let password = auth.password.expose_secret();
    // Load at least the requested window (so a client that reconnects after a
    // long offline period still gets reminders it asked for), clamped to a
    // bounded horizon to keep the calendar query cheap and predictable.
    let load_start = window_start.min(now).max(now - chrono::Duration::days(365));
    let load_end = window_end.max(now).min(now + chrono::Duration::days(365));
    let items =
        match load_current_calendar_items(state, owner, password, Some((load_start, load_end)))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "GetReminders: failed to load calendar items");
                return operation_error_response(
                    &EwsAction::GetReminders,
                    "ErrorInternalServerError",
                    "An internal error occurred while loading calendar items",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };

    // Cap the returned set to bound the response for pathological data.
    let max_items = extract_int(body, b"MaxItems", 200).clamp(1, 2000);

    // Recorded Dismiss/Snooze actions, keyed by (item, occurrence).
    let reminder_state: std::collections::HashMap<(String, String), Option<String>> =
        match state.storage.list_reminder_state(owner).await {
            Ok(rows) => rows
                .into_iter()
                .map(|(id, occurrence, snooze)| ((id, occurrence), snooze))
                .collect(),
            Err(e) => {
                // Serving the reminders is still correct without the suppression
                // state; a storage failure must not black out the user's alerts.
                tracing::error!(error = %e, "GetReminders: failed to load reminder state");
                std::collections::HashMap::new()
            }
        };

    let mut reminders_xml = String::new();
    let mut count = 0usize;
    for current in &items {
        if count >= max_items {
            break;
        }
        let item = &current.item;
        // A Dismiss/Snooze recorded for THIS occurrence suppresses it (or
        // re-surfaces it at the snooze instant). The occurrence is chosen by
        // walking forward from the window (minus a snooze lookback) and testing
        // the EFFECTIVE instant, so a reminder snoozed INTO the window is still
        // surfaced — the previous code rejected it on its original due time
        // before the snooze state was ever consulted.
        let Some(occurrence) = reminder_occurrence_in_window(
            item,
            &current.row.server_id,
            &reminder_state,
            window_start,
            window_end,
            now,
        ) else {
            continue;
        };

        // The ChangeKey carries the occurrence so the client's later
        // PerformReminderAction targets exactly this reminder.
        let ck = reminder_item_ref_change_key(
            &changekey_for_item(&current.row),
            &reminder_occurrence_key(occurrence.reminder_due),
        );
        let mut xml = String::new();
        let _ = write!(
            xml,
            r#"<t:Reminder><t:Subject>{}</t:Subject><t:ReminderTime>{}</t:ReminderTime><t:StartDate>{}</t:StartDate><t:EndDate>{}</t:EndDate><t:ItemId Id="{}" ChangeKey="{}" /><t:ReminderGroup>Calendar</t:ReminderGroup><t:UID>{}</t:UID>"#,
            xml_escape(&item.subject),
            crate::util::format_ews_datetime(&occurrence.show_at),
            crate::util::format_ews_datetime(&occurrence.occurrence_start),
            crate::util::format_ews_datetime(&occurrence.occurrence_end),
            xml_escape(&current.row.server_id),
            xml_escape(&ck),
            xml_escape(&item.uid),
        );
        if !item.location.is_empty() {
            let _ = write!(
                xml,
                "<t:Location>{}</t:Location>",
                xml_escape(&item.location)
            );
        }
        xml.push_str("</t:Reminder>");
        reminders_xml.push_str(&xml);
        count += 1;
    }

    let inner = format!(
        r#"<m:GetRemindersResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessages>
    <m:GetRemindersResponseMessage ResponseClass="Success">
      <m:ResponseCode>NoError</m:ResponseCode>
      <m:Reminders>{}</m:Reminders>
    </m:GetRemindersResponseMessage>
  </m:ResponseMessages>
</m:GetRemindersResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, reminders_xml
    );
    soap_ok(inner)
}

/// One reminder occurrence selected for display.
struct ReminderOccurrence {
    occurrence_start: chrono::DateTime<Utc>,
    occurrence_end: chrono::DateTime<Utc>,
    /// The occurrence's reminder DUE time: the `reminder_state` storage key.
    reminder_due: chrono::DateTime<Utc>,
    /// The instant the client must DISPLAY (`<t:ReminderTime>`): the original
    /// due time, or the snooze instant. Never the storage key.
    show_at: chrono::DateTime<Utc>,
}

/// The reminder occurrence to DISPLAY for `item`.
///
/// A SNOOZED occurrence that predates the window is surfaced by consulting the
/// recorded states directly (a snooze can move any occurrence into the window),
/// and the recurrence walk itself starts at the first occurrence whose reminder
/// is due inside the window. Window membership is decided on the EFFECTIVE
/// instant (the recorded snooze when there is one, otherwise the original due
/// time).
fn reminder_occurrence_in_window(
    item: &crate::calendar::CalendarItem,
    server_id: &str,
    reminder_state: &std::collections::HashMap<(String, String), Option<String>>,
    window_start: chrono::DateTime<Utc>,
    window_end: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) -> Option<ReminderOccurrence> {
    /// Backstop against a pathological recurrence rule.
    const MAX_OCCURRENCES: usize = 512;
    let lead = chrono::Duration::minutes(i64::from(item.reminder?.unsigned_abs().min(525_600)));
    // Occurrences BEFORE the window can only still be displayed if the client
    // SNOOZED one into it — and those are exactly the recorded states, so they
    // are consulted directly instead of walking the recurrence from a fixed
    // lookback. An hourly series over a 30-day lookback is 720 occurrences: it
    // used to burn the whole occurrence budget before any in-window occurrence
    // was ever reached, hiding the reminder entirely.
    let mut carried: Option<ReminderOccurrence> = None;
    for ((item_id, occurrence_key), state) in reminder_state {
        if item_id != server_id {
            continue;
        }
        let Some(reminder_due) = crate::calendar::parse_datetime(occurrence_key) else {
            continue;
        };
        // Due in or after the window: the forward walk below covers it.
        if reminder_due >= window_start {
            continue;
        }
        let Some(show_at) = reminder_show_instant(Some(state), reminder_due, now, window_end)
        else {
            continue;
        };
        if show_at < window_start || show_at > window_end {
            continue;
        }
        // The occurrence the snooze belongs to: its due instant is `lead`
        // before the occurrence start, exactly how it was recorded.
        let occurrence_start = reminder_due + lead;
        let occurrence = ReminderOccurrence {
            occurrence_start,
            occurrence_end: occurrence_start + (item.end - item.start),
            reminder_due,
            show_at,
        };
        if carried
            .as_ref()
            .is_none_or(|c| occurrence.occurrence_start < c.occurrence_start)
        {
            carried = Some(occurrence);
        }
    }
    if carried.is_some() {
        return carried;
    }
    // Every remaining candidate has its reminder due at or after the window
    // start, so the walk begins there: no occurrence before the window can
    // consume the budget.
    let mut cursor = window_start + lead;
    for _ in 0..MAX_OCCURRENCES {
        let occurrence_start = next_occurrence_start(item, cursor)?;
        let occurrence_end = occurrence_start + (item.end - item.start);
        let reminder_due = occurrence_start - lead;
        if reminder_due > window_end && occurrence_start > window_end {
            return None;
        }
        let state_key = (server_id.to_string(), reminder_occurrence_key(reminder_due));
        if let Some(show_at) = reminder_show_instant(
            reminder_state.get(&state_key),
            reminder_due,
            now,
            window_end,
        ) && show_at >= window_start
            && show_at <= window_end
        {
            // `show_at` is the EFFECTIVE instant the client must display: the
            // original due time, or the snooze instant. `reminder_due` stays the
            // storage key of the occurrence.
            return Some(ReminderOccurrence {
                occurrence_start,
                occurrence_end,
                reminder_due,
                show_at,
            });
        }
        cursor = occurrence_start + chrono::Duration::seconds(1);
    }
    None
}

/// The stable storage key of one reminder occurrence.
fn reminder_occurrence_key(reminder_due: chrono::DateTime<Utc>) -> String {
    reminder_due.to_rfc3339()
}

/// Separator between an item's ChangeKey and its occurrence key in the
/// `<t:ItemId ChangeKey>` a `GetReminders` response hands the client. A
/// gateway ChangeKey is a hex digest, so `~` can never appear in one.
const REMINDER_OCCURRENCE_SEPARATOR: char = '~';

/// The `<t:ItemId/@ChangeKey>` a reminder carries: the item's ChangeKey plus the
/// occurrence it refers to. `PerformReminderAction` echoes it back, so the
/// action lands on the reminder the client actually displayed instead of a
/// re-derived occurrence.
fn reminder_item_ref_change_key(change_key: &str, occurrence: &str) -> String {
    format!("{change_key}{REMINDER_OCCURRENCE_SEPARATOR}{occurrence}")
}

/// Split an echoed reminder `ChangeKey` back into `(item change key,
/// occurrence key)`. Anything without a separator (a client echoing the plain
/// item ChangeKey, or a foreign client) is not occurrence-qualified.
fn split_reminder_item_ref(change_key: &str) -> Option<(&str, &str)> {
    change_key
        .split_once(REMINDER_OCCURRENCE_SEPARATOR)
        .filter(|(ck, occ)| !ck.is_empty() && !occ.is_empty())
}

/// Apply a recorded reminder action to a due instant: `None` hides the
/// reminder (it was dismissed), `Some(t)` is the instant to show it at (the
/// original due time, or the snooze instant).
fn reminder_show_instant(
    state: Option<&Option<String>>,
    reminder_due: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
    window_end: chrono::DateTime<Utc>,
) -> Option<chrono::DateTime<Utc>> {
    match state {
        None => Some(reminder_due),
        Some(None) => None,
        Some(Some(snooze)) => {
            // An unreadable snooze instant must not hide the reminder forever:
            // fail open to the original due time.
            let Some(snooze_until) = crate::calendar::parse_datetime(snooze) else {
                return Some(reminder_due);
            };
            // Still snoozed and beyond the window: nothing to show yet. A
            // snooze instant that has passed re-surfaces the reminder (the
            // client dismisses it again, which records a new action).
            if snooze_until > now && snooze_until > window_end {
                return None;
            }
            Some(snooze_until)
        }
    }
}

/// Parse the reminder request window (`BeginTime`/`EndTime`). Defaults to a
/// bounded "now → now+14 days" window when the client omits either bound.
fn parse_reminder_window(
    body: &str,
    now: chrono::DateTime<Utc>,
) -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
    let parse = |tag: &[u8]| -> Option<chrono::DateTime<Utc>> {
        // Use the shared EWS date-time parser so offsetless xs:dateTime values
        // (e.g. `2026-01-01T09:00:00`) parse consistently with the rest of the
        // EWS surface instead of silently falling back to the default window.
        extract_first_tag_text(body, tag).and_then(|s| crate::calendar::parse_datetime(&s))
    };
    let start = parse(b"BeginTime").unwrap_or_else(|| now - chrono::Duration::days(30));
    let end = parse(b"EndTime").unwrap_or_else(|| now + chrono::Duration::days(14));
    (start, end)
}

/// One `<t:ReminderItemAction>` ([MS-OXWSMTGS] §3.1.4.7.3.4).
struct ReminderAction {
    action_type: String,
    item_id: String,
    /// The `ItemId/@ChangeKey` the client echoes from `GetReminders`. It carries
    /// the OCCURRENCE the client was shown (see
    /// [`reminder_item_ref_change_key`]), so an action targets exactly that
    /// reminder even when the gateway's window defaults moved on since.
    change_key: String,
    new_reminder_time: Option<String>,
}

impl ReminderAction {
    /// `Some(true)` = Dismiss, `Some(false)` = Snooze, `None` = not one of the
    /// two `t:ReminderActionType` values (§3.1.4.7.4.1).
    fn dismissal(&self) -> Option<bool> {
        match self.action_type.to_ascii_lowercase().as_str() {
            "dismiss" => Some(true),
            "snooze" => Some(false),
            _ => None,
        }
    }

    /// When a snoozed reminder must re-surface. `NewReminderTime` is optional
    /// (§3.1.4.7.3.4) and the client normally sends its own snooze duration;
    /// the Exchange default of five minutes applies when it is absent or
    /// unreadable.
    fn snooze_until(&self, now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
        self.new_reminder_time
            .as_deref()
            .and_then(crate::calendar::parse_datetime)
            .unwrap_or(now + chrono::Duration::minutes(5))
    }
}

/// `Err` when the request body is malformed: a partially parsed batch must not
/// be applied (`Dismiss` is a persisted state change).
fn parse_reminder_actions(body: &str) -> Result<Vec<ReminderAction>, quick_xml::Error> {
    Ok(extract_all_tag_blocks_checked(body, b"ReminderItemAction")?
        .into_iter()
        .map(|block| ReminderAction {
            // A missing ItemId keeps the action (with an empty id) so the
            // request-level validation rejects the WHOLE request instead of the
            // action being silently dropped.
            action_type: extract_first_tag_text(&block, b"ActionType").unwrap_or_default(),
            item_id: extract_first_attr(&block, b"ItemId", b"Id").unwrap_or_default(),
            change_key: extract_first_attr(&block, b"ItemId", b"ChangeKey").unwrap_or_default(),
            new_reminder_time: extract_first_tag_text(&block, b"NewReminderTime"),
        })
        .collect())
}

/// Handle EWS PerformReminderAction ([MS-OXWSCORE] §3.1.4.2 /
/// [MS-OXWSMTGS] §3.1.4.7.4.1).
///
/// Each `ReminderItemAction` carries an `ActionType` (`Dismiss`/`Snooze`), the
/// `ItemId` and, for a snooze, the optional `NewReminderTime`. The action is
/// PERSISTED per reminder occurrence (`reminder_state`) and `GetReminders`
/// honours it — the previous behaviour acknowledged both actions without
/// recording anything, so a dismissed reminder came straight back on the next
/// reminder read.
async fn handle_perform_reminder_action(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let actions = match parse_reminder_actions(body) {
        Ok(actions) => actions,
        Err(e) => {
            tracing::error!(error = %e, "PerformReminderAction: malformed request body");
            return operation_error_response(
                &EwsAction::PerformReminderAction,
                "ErrorInvalidRequest",
                "The PerformReminderAction body is not well-formed XML",
                StatusCode::OK,
            );
        }
    };
    if actions.is_empty() {
        return operation_error_response(
            &EwsAction::PerformReminderAction,
            "ErrorInvalidIdMalformed",
            "PerformReminderAction requires at least one ReminderItemAction",
            StatusCode::BAD_REQUEST,
        );
    }
    for action in &actions {
        if action.item_id.is_empty() {
            return operation_error_response(
                &EwsAction::PerformReminderAction,
                "ErrorInvalidIdMalformed",
                "Each ReminderItemAction requires ItemId/@Id",
                StatusCode::BAD_REQUEST,
            );
        }
        if action.dismissal().is_none() {
            return operation_error_response(
                &EwsAction::PerformReminderAction,
                "ErrorInvalidRequest",
                "ActionType must be Dismiss or Snooze",
                StatusCode::OK,
            );
        }
    }

    // The occurrence an action targets is the reminder the client was shown,
    // computed with the same helper `GetReminders` uses. `PerformReminderAction`
    // carries no window of its own, so the default window applies — the same
    // defaults a `GetReminders` request without explicit bounds gets.
    let now = chrono::Utc::now();
    let (window_start, window_end) = parse_reminder_window(body, now);
    let owner = owner_from_username(&auth.username);
    let password = auth.password.expose_secret();
    let load_start = window_start.min(now).max(now - chrono::Duration::days(365));
    let load_end = window_end.max(now).min(now + chrono::Duration::days(365));
    // Recorded Dismiss/Snooze actions, keyed by (item, occurrence) — the SAME
    // state `GetReminders` consults, so the occurrence an action targets is
    // exactly the one the client was shown (a snoozed occurrence re-surfaces at
    // its snooze instant, and dismissing it must target THAT occurrence).
    let reminder_state: std::collections::HashMap<(String, String), Option<String>> =
        match state.storage.list_reminder_state(owner).await {
            Ok(rows) => rows
                .into_iter()
                .map(|(id, occurrence, snooze)| ((id, occurrence), snooze))
                .collect(),
            Err(e) => {
                tracing::error!(error = %e, "PerformReminderAction: failed to load reminder state");
                return operation_error_response(
                    &EwsAction::PerformReminderAction,
                    "ErrorInternalServerError",
                    "Failed to load the reminder state",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
    let mut occurrence_by_id: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // BOTH actions need the occurrence: a snooze is recorded against it just
    // like a dismissal, and a Snooze-only request that resolved nothing used to
    // be acknowledged without recording anything (the reminder then re-appeared
    // at its original due time).
    {
        match load_current_calendar_items(state, owner, password, Some((load_start, load_end)))
            .await
        {
            Ok(items) => {
                for current in &items {
                    // Resolve the occurrence with the EXACT helper `GetReminders`
                    // uses for the same window, so an action can never target a
                    // different occurrence than the one the client was shown.
                    if let Some(occurrence) = reminder_occurrence_in_window(
                        &current.item,
                        &current.row.server_id,
                        &reminder_state,
                        window_start,
                        window_end,
                        now,
                    ) {
                        occurrence_by_id.insert(
                            current.row.server_id.clone(),
                            reminder_occurrence_key(occurrence.reminder_due),
                        );
                    }
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "PerformReminderAction: failed to load calendar items");
                return operation_error_response(
                    &EwsAction::PerformReminderAction,
                    "ErrorInternalServerError",
                    "An internal error occurred while loading calendar items",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }

    // RESOLVE EVERY action before writing ANY state: a batch that fails midway
    // must not leave the first actions recorded while the client is told the
    // whole request failed (a retry would then re-apply them against a different
    // window). Each item's real ChangeKey is resolved here too — the
    // `UpdatedItemIds` entry must carry it, since echoing the id as the
    // ChangeKey made a client comparing it against the id it held see a phantom
    // change.
    //
    // The occurrence comes from the ChangeKey the client echoed from
    // `GetReminders` when it is occurrence-qualified and plausible; otherwise
    // the gateway re-derives it with the SAME helper `GetReminders` uses, so a
    // client that does not echo the ChangeKey still works.
    let mut updated_xml = String::new();
    let mut writes: Vec<(String, String, Option<String>)> = Vec::with_capacity(actions.len());
    let occurrence_bounds = (
        load_start - chrono::Duration::minutes(30),
        load_end + chrono::Duration::minutes(120),
    );
    for action in &actions {
        let item_id = &action.item_id;
        let row = match state
            .storage
            .get_ews_item_by_server_id(&auth.username, item_id)
            .await
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                return operation_error_response(
                    &EwsAction::PerformReminderAction,
                    "ErrorItemNotFound",
                    "Reminder item not found",
                    StatusCode::OK,
                );
            }
            Err(e) => {
                tracing::error!(error = %e, item_id = %item_id, "PerformReminderAction: item lookup failed");
                return operation_error_response(
                    &EwsAction::PerformReminderAction,
                    "ErrorInternalServerError",
                    "Failed to load the reminder item",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        };
        let ck = changekey_for_item(&row);
        let _ = write!(
            updated_xml,
            r#"<t:ItemId Id="{}" ChangeKey="{}" />"#,
            xml_escape(item_id),
            xml_escape(&ck)
        );
        let echoed_occurrence = split_reminder_item_ref(&action.change_key)
            .map(|(_, occurrence)| occurrence.to_string())
            .filter(|occurrence| {
                crate::calendar::parse_datetime(occurrence)
                    .is_some_and(|due| due >= occurrence_bounds.0 && due <= occurrence_bounds.1)
            });
        let Some(occurrence) = echoed_occurrence.or_else(|| occurrence_by_id.get(item_id).cloned())
        else {
            // The reminder is not being displayed (dismissed, or not due in the
            // window): recording nothing and answering Success would tell the
            // client the action was applied.
            tracing::warn!(
                item_id = %item_id,
                "PerformReminderAction: no reminder occurrence in the window; rejecting the action"
            );
            return operation_error_response(
                &EwsAction::PerformReminderAction,
                "ErrorInvalidRequest",
                "The reminder is not currently displayed for this item",
                StatusCode::OK,
            );
        };
        let snooze = match action.dismissal() {
            Some(false) => Some(action.snooze_until(now).to_rfc3339()),
            _ => None,
        };
        writes.push((item_id.clone(), occurrence, snooze));
    }
    // ONE transaction: a partial batch is rolled back, so the response can only
    // be a Success for a request whose actions were all recorded.
    if let Err(e) = state.storage.set_reminder_states(owner, &writes).await {
        tracing::error!(error = %e, "PerformReminderAction: failed to record the reminder actions");
        return operation_error_response(
            &EwsAction::PerformReminderAction,
            "ErrorInternalServerError",
            "Failed to record the reminder action",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }

    let inner = format!(
        r#"<m:PerformReminderActionResponse xmlns:m="{}" xmlns:t="{}">
  <m:ResponseMessages>
    <m:PerformReminderActionResponseMessage ResponseClass="Success">
      <m:ResponseCode>NoError</m:ResponseCode>
      <m:UpdatedItemIds>{}</m:UpdatedItemIds>
    </m:PerformReminderActionResponseMessage>
  </m:ResponseMessages>
</m:PerformReminderActionResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, updated_xml
    );
    soap_ok(inner)
}

async fn handle_get_persona(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    // `GetPersona` resolves a single persona by `PersonaId` (which the gateway
    // renders as the SMTP address in `FindPeople`/`ResolveNames`) or by an
    // inline `EmailAddress` (MS-OXWSPERS §3.1.4.2.3.1). The `PersonaId` is an
    // ItemIdType whose `Id` attribute carries the address; the `EmailAddress`
    // selector is an `EmailAddressType` whose inner `EmailAddress` element (not
    // the optional `Name`) is the SMTP address. When neither identifier is
    // supplied, resolve the authenticated caller instead; an explicitly
    // supplied identifier is never silently replaced.
    let person_id = extract_first_attr(body, b"PersonaId", b"Id");
    let email_address = extract_tag_texts(body, b"EmailAddress")
        .into_iter()
        .find(|s| s.contains('@'));
    // Only default to the caller when no identifier was supplied at all; a
    // supplied (even malformed) identifier is resolved as-is and yields
    // `ErrorItemNotFound` when it cannot be found (the directory resolver
    // already returns `None` for a non-email string).
    let target = person_id
        .or(email_address)
        .unwrap_or_else(|| auth.username.clone());

    // Resolve via directory when one is configured and reachable.
    if let Some(dir) = &state.directory {
        let target_clone = target.clone();
        let dir_clone = dir.clone();
        let resolved =
            tokio::task::spawn_blocking(move || dir_clone.resolve_email_blocking(&target_clone))
                .await;
        match resolved {
            Ok(Ok(Some(contact))) => {
                // The `Persona` element is in the messages namespace (`m:`), and
                // holds the `PersonaType` fields directly — there is no nested
                // `<t:Persona>` element here (MS-OXWSPERS §3.1.4.2.3.2).
                let inner = format!(
                    r#"<m:GetPersonaResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetPersonaResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Persona>{}</m:Persona></m:GetPersonaResponseMessage></m:ResponseMessages></m:GetPersonaResponse>"#,
                    EWS_MSG_NS,
                    EWS_TYPE_NS,
                    persona_fields_from_contact(&contact),
                );
                return soap_ok(inner);
            }
            Ok(Ok(None)) => {
                // Not in the directory (or a non-resolvable identifier): report
                // a failed operation, not a fabricated identity. EWS uses
                // `ResponseClass="Error"` with `ErrorItemNotFound` so clients
                // do not treat the missing persona as a success.
                let inner = format!(
                    r#"<m:GetPersonaResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetPersonaResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorItemNotFound</m:ResponseCode></m:GetPersonaResponseMessage></m:ResponseMessages></m:GetPersonaResponse>"#,
                    EWS_MSG_NS, EWS_TYPE_NS,
                );
                return soap_ok(inner);
            }
            Ok(Err(e)) => {
                tracing::warn!(target: "ews", "Directory resolve error: {}", e);
                return soap_fault(
                    "ErrorDirectorySearch",
                    "Failed to resolve persona",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
            Err(e) => {
                tracing::error!(target: "ews", "Directory task join error: {}", e);
                return soap_fault(
                    "ErrorDirectorySearch",
                    "Directory resolve task failed",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    }

    // No directory: only the CALLER's own persona can be resolved. A supplied
    // identifier naming anyone else must be reported as not found rather than
    // answered with the caller's identity under someone else's name.
    let normalized = target.trim().trim_start_matches("mailto:");
    if !normalized.eq_ignore_ascii_case(&auth.username) {
        let inner = format!(
            r#"<m:GetPersonaResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetPersonaResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorItemNotFound</m:ResponseCode></m:GetPersonaResponseMessage></m:ResponseMessages></m:GetPersonaResponse>"#,
            EWS_MSG_NS, EWS_TYPE_NS,
        );
        return soap_ok(inner);
    }
    let self_contact = Contact {
        display_name: auth.username.clone(),
        email: auth.username.clone(),
        title: None,
        office: None,
        phone: None,
        department: None,
        company: None,
        last_modified: None,
    };
    let inner = format!(
        r#"<m:GetPersonaResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages><m:GetPersonaResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Persona>{}</m:Persona></m:GetPersonaResponseMessage></m:ResponseMessages></m:GetPersonaResponse>"#,
        EWS_MSG_NS,
        EWS_TYPE_NS,
        persona_fields_from_contact(&self_contact),
    );
    soap_ok(inner)
}

async fn handle_create_attachment(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let Some(parsed) = parse_create_attachment_request(body) else {
        return operation_error_response(
            &EwsAction::CreateAttachment,
            "ErrorInvalidRequest",
            "Could not parse CreateAttachment request",
            StatusCode::BAD_REQUEST,
        );
    };
    let owner = crate::util::normalize_email(&auth.username);
    match state
        .attachment_manager
        .create_file_attachment(&crate::attachment::CreateAttachmentParams {
            owner: &owner,
            parent_item_server_id: &parsed.parent_item_id,
            name: &parsed.name,
            content_type: &parsed.content_type,
            content_base64: &parsed.content_base64,
            is_inline: parsed.is_inline,
            content_id: parsed.content_id.as_deref(),
            content_location: parsed.content_location.as_deref(),
        })
        .await
    {
        Ok(attachment) => {
            let inner = render_create_attachment_response(&attachment.id, &parsed.parent_item_id);
            soap_ok(inner)
        }
        Err(e) => {
            tracing::error!(error = %e, "CreateAttachment failed");
            operation_error_response(
                &EwsAction::CreateAttachment,
                "ErrorSavePropertyError",
                "An internal error occurred while saving the attachment",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    }
}

async fn handle_get_attachment(state: &Arc<AppState>, auth: &AuthContext, body: &str) -> Response {
    let attachment_ids = parse_get_attachment_request(body);
    let owner = crate::util::normalize_email(&auth.username);
    let mut attachments_xml = String::new();
    for id in &attachment_ids {
        match state.attachment_manager.get_attachment(&owner, id).await {
            Ok(Some(attachment)) => {
                attachments_xml.push_str(&render_file_attachment_xml(&attachment, true));
            }
            Ok(None) => {
                let _ = write!(
                    attachments_xml,
                    r#"<t:FileAttachment><t:AttachmentId Id="{}"/><t:Name>NotFound</t:Name></t:FileAttachment>"#,
                    xml_escape(id)
                );
            }
            Err(e) => {
                tracing::warn!("GetAttachment error for {}: {}", id, e);
            }
        }
    }
    let inner = render_get_attachment_response(&attachments_xml);
    soap_ok(inner)
}

async fn handle_delete_attachment(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let owner = crate::util::normalize_email(&auth.username);
    let Some(parsed) = parse_delete_attachment_request(body) else {
        return operation_error_response(
            &EwsAction::DeleteAttachment,
            "ErrorInvalidRequest",
            "Could not parse DeleteAttachment request",
            StatusCode::BAD_REQUEST,
        );
    };
    match state
        .attachment_manager
        .delete_attachment(&owner, &parsed.attachment_id)
        .await
    {
        Ok(Some(root_item_id)) => {
            let inner = crate::attachment::render_delete_attachment_response(&root_item_id);
            soap_ok(inner)
        }
        Ok(None) => operation_error_response(
            &EwsAction::DeleteAttachment,
            "ErrorItemNotFound",
            "Attachment not found",
            StatusCode::NOT_FOUND,
        ),
        Err(e) => {
            tracing::error!(error = %e, "DeleteAttachment failed");
            operation_error_response(
                &EwsAction::DeleteAttachment,
                "ErrorDeleteOperationFailed",
                "An internal error occurred while deleting the attachment",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    }
}

/// Handle EWS GetUserConfiguration operation (MS-OXWSUSRCFG §3.1.4.3).
///
/// Classic Outlook reads several per-user "Options" objects through this operation,
/// most notably the calendar **working hours** (`Name="WorkHours"`) and the
/// master category list (`Name="CategoryList"`). The gateway has no Stalwart-side
/// store for arbitrary user-configuration blobs, so it derives the values it
/// genuinely knows and returns deterministic, spec-conformant defaults for the
/// rest:
///
///   * `WorkHours`  → a real `<t:WorkingHours>` block (Mon–Fri 08:00–17:00 UTC)
///     encoded exactly as Exchange stores it (base64 UTF-8 XML inside the
///     configuration dictionary), so the Options→Calendar "work hours" UI
///     renders rather than appearing blank.
///   * `CategoryList` → the union of the account's JMAP `Email` `keywords`
///     (excluding the `$`-prefixed system keywords), surfaced as a `StringArray`
///     dictionary entry — real, per-account data.
///   * any other name → an empty `Dictionary` (the spec's "no object stored"
///     shape).
async fn handle_get_user_configuration(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    // Parse the request to extract the configuration name and folder reference.
    // We need to echo these back in the response to satisfy client expectations.

    // Extract Name attribute from UserConfigurationName element.
    let config_name = extract_first_attr(body, b"UserConfigurationName", b"Name")
        .unwrap_or_else(|| "Default".to_string());

    // Determine the folder reference: either FolderId or DistinguishedFolderId inside UserConfigurationName.
    // We'll reconstruct it with the original Id value, properly XML-escaped.
    let folder_id = extract_first_attr(body, b"FolderId", b"Id");
    let distinguished_id = extract_first_attr(body, b"DistinguishedFolderId", b"Id");

    let folder_ref_xml = match (&folder_id, &distinguished_id) {
        (Some(fid), _) => format!(r#"<t:FolderId Id="{}" />"#, xml_escape(fid)),
        (None, Some(did)) => {
            format!(r#"<t:DistinguishedFolderId Id="{}" />"#, xml_escape(did))
        }
        _ => r#"<t:DistinguishedFolderId Id="msgfolderroot" />"#.to_string(),
    };

    // Generate a deterministic synthetic ItemId for the UserConfiguration object itself.
    let mut h = Sha256::new();
    h.update(auth.username.as_bytes());
    h.update(config_name.as_bytes());
    let digest = h.finalize();
    let synthetic_id = format!("uc-{}", const_hex::encode(&digest[..12]));
    // The ChangeKey for a UserConfiguration object is typically a version string.
    // We use a simple static ChangeKey because these configs never change.
    let change_key = "1";

    // Determine ParentFolderId according to MS-OXWSUSRCFG.
    // If the requested folder (identified by FolderId or DistinguishedFolderId) is supported,
    // use it as the parent. Otherwise, fall back to MsgFolderRoot.
    let owner = owner_from_username(&auth.username);
    let parent_folder = {
        match (folder_id, distinguished_id) {
            (Some(fid), _) => resolve_folder_id(&fid, owner)
                .filter(|f| f.is_supported())
                .unwrap_or(DistinguishedFolder::MsgFolderRoot),
            (None, Some(did)) => {
                let df = match did.to_ascii_lowercase().as_str() {
                    "msgfolderroot" | "root" => DistinguishedFolder::MsgFolderRoot,
                    "calendar" => DistinguishedFolder::Calendar,
                    "inbox" => DistinguishedFolder::Inbox,
                    "sentitems" => DistinguishedFolder::SentItems,
                    "deleteditems" => DistinguishedFolder::DeletedItems,
                    "drafts" => DistinguishedFolder::Drafts,
                    "outbox" => DistinguishedFolder::Outbox,
                    "junkemail" | "junk" => DistinguishedFolder::JunkEmail,
                    _ => DistinguishedFolder::MsgFolderRoot,
                };
                if df.is_supported() {
                    df
                } else {
                    DistinguishedFolder::MsgFolderRoot
                }
            }
            _ => DistinguishedFolder::MsgFolderRoot,
        }
    };
    let parent_fid = folder_id_for(owner, parent_folder);
    let parent_prefix_len = parent_fid.find('-').map(|i| i + 1).unwrap_or(4);
    let parent_ck = &parent_fid[parent_prefix_len..];
    let parent_folder_id_xml = format!(
        r#"<t:ParentFolderId Id="{}" ChangeKey="{}" />"#,
        xml_escape(&parent_fid),
        parent_ck
    );

    // Build the configuration dictionary for the requested object name. Only
    // the objects the gateway can derive real data for are populated; the rest
    // are returned empty per the "no object stored" shape.
    // Prefer a persisted configuration object written via
    // SetUserConfiguration/UpdateUserConfiguration (stored in the user_config
    // table, keyed with the same folder semantics as ews_folder_ops). Fall back
    // to the derived dictionary when nothing was stored.
    let (dictionary_xml, xml_data_xml, binary_data_xml, stored_change_key): (
        String,
        String,
        String,
        Option<i64>,
    ) = {
        let owner = owner_from_username(&auth.username);
        let folder_key = if let Some(d) = extract_first_attr(body, b"DistinguishedFolderId", b"Id")
        {
            d.to_ascii_lowercase()
        } else if let Some(f) = extract_first_attr(body, b"FolderId", b"Id") {
            f
        } else {
            "msgfolderroot".to_string()
        };
        match state
            .storage
            .get_user_config(owner, &folder_key, &config_name)
            .await
        {
            Ok(Some(row)) => {
                let dict = row.dictionary.unwrap_or_default();
                let xml = row
                    .xml_data
                    .map(|x| format!("<t:XmlData>{}</t:XmlData>", x))
                    .unwrap_or_default();
                let bin = row
                    .binary_data
                    .map(|b| format!("<t:BinaryData>{}</t:BinaryData>", b))
                    .unwrap_or_default();
                (dict, xml, bin, Some(row.change_key))
            }
            Ok(None) => (
                build_user_configuration_dictionary(state, auth, &config_name).await,
                String::new(),
                String::new(),
                None,
            ),
            Err(e) => {
                // A storage failure indistinguishable from "no row" would
                // return synthesized data under NoError and hide the real
                // persisted configuration, even after it was written. Surface
                // the failure instead.
                tracing::error!(error = %e, "user_config read failed");
                return operation_error_response(
                    &EwsAction::GetUserConfiguration,
                    "ErrorInternalServerError",
                    "Could not read the requested user configuration",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
        }
    };
    let change_key = stored_change_key
        .map(|k| k.to_string())
        .unwrap_or_else(|| change_key.to_string());

    let response_xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>
    {svi}
  </s:Header>
  <s:Body>
    <m:GetUserConfigurationResponse xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ResponseMessages>
        <m:GetUserConfigurationResponseMessage ResponseClass="Success">
          <m:ResponseCode>NoError</m:ResponseCode>
          <m:UserConfiguration>
            <t:UserConfigurationName Name="{}">{}</t:UserConfigurationName>
            {}
            <t:ItemId Id="{}" ChangeKey="{}" />
            <t:Dictionary>{}</t:Dictionary>{}{}
          </m:UserConfiguration>
        </m:GetUserConfigurationResponseMessage>
      </m:ResponseMessages>
    </m:GetUserConfigurationResponse>
  </s:Body>
</s:Envelope>"#,
        xml_escape(&config_name),
        folder_ref_xml,
        parent_folder_id_xml,
        STANDARD.encode(&synthetic_id),
        change_key,
        dictionary_xml,
        xml_data_xml,
        binary_data_xml,
        svi = version::current().render_ews_header(EWS_TYPE_NS),
    );

    ews_response(StatusCode::OK, response_xml)
}

/// Build the `UserConfiguration` dictionary for a named configuration object.
///
/// Returns the inner `<t:DictionaryEntry>` XML (or empty string) for the
/// requested `config_name`. Only the objects the gateway can derive real data
/// for are populated:
///
///   * `WorkHours`   → a `WorkingHours` block (Mon–Fri 08:00–17:00 UTC), stored
///     in the `ByteArray` value form Exchange uses (base64 of the UTF-8 XML
///     `<t:WorkingHours>` fragment).
///   * `CategoryList` → the account's JMAP email keyword labels (excluding
///     `$`-prefixed system keywords) as a `StringArray`.
///
/// Anything else returns an empty string (empty dictionary).
async fn build_user_configuration_dictionary(
    state: &Arc<AppState>,
    auth: &AuthContext,
    config_name: &str,
) -> String {
    match config_name.to_ascii_lowercase().as_str() {
        "workhours" | "work hours" => {
            // A fixed zero-bias (UTC) time zone matching the documented 08:00–17:00 UTC
            // work period. No daylight rule is declared so the reported hours do not
            // drift by ±60m for part of the year.
            let working_hours_xml = r#"<t:WorkingHours xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><t:TimeZone><t:Bias>0</t:Bias><t:StandardTime><t:Bias>0</t:Bias><t:Time>00:00:00</t:Time><t:DayOrder>1</t:DayOrder><t:Month>1</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:StandardTime><t:DaylightTime><t:Bias>0</t:Bias><t:Time>00:00:00</t:Time><t:DayOrder>1</t:DayOrder><t:Month>1</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:DaylightTime></t:TimeZone><t:WorkingPeriodArray><t:WorkingPeriod><t:DayOfWeek>Monday Tuesday Wednesday Thursday Friday</t:DayOfWeek><t:StartTimeInMinutes>480</t:StartTimeInMinutes><t:EndTimeInMinutes>1020</t:EndTimeInMinutes></t:WorkingPeriod></t:WorkingPeriodArray></t:WorkingHours>"#;
            let encoded = STANDARD.encode(working_hours_xml.as_bytes());
            format!(
                r#"<t:DictionaryEntry><t:DictionaryKey><t:Type>String</t:Type><t:Value>WorkHours</t:Value></t:DictionaryKey><t:DictionaryValue><t:Type>ByteArray</t:Type><t:Value>{}</t:Value></t:DictionaryValue></t:DictionaryEntry>"#,
                encoded
            )
        }
        "categorylist" | "category list" | "categories" => {
            let labels = collect_jmap_category_labels(state, auth).await;
            if labels.is_empty() {
                return String::new();
            }
            let value = labels.join(",");
            format!(
                r#"<t:DictionaryEntry><t:DictionaryKey><t:Type>String</t:Type><t:Value>CategoryList</t:Value></t:DictionaryKey><t:DictionaryValue><t:Type>StringArray</t:Type><t:Value>{}</t:Value></t:DictionaryValue></t:DictionaryEntry>"#,
                xml_escape(&value)
            )
        }
        _ => String::new(),
    }
}

/// Collect the union of the account's JMAP email `keywords` (excluding the
/// `$`-prefixed system keywords) to serve as the master category list.
async fn collect_jmap_category_labels(state: &Arc<AppState>, auth: &AuthContext) -> Vec<String> {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return Vec::new();
    };
    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(_) => return Vec::new(),
    };
    // Sample a bounded page of recent emails to derive the label set. The master
    // category list is, in practice, the distinct set of user labels; a bounded
    // sample is sufficient and bounds the query cost.
    let result = match jmap
        .query_emails(crate::jmap::QueryEmailsParams {
            account_id: &account_id,
            filter: Some(serde_json::json!({})),
            sort: None,
            position: 0,
            limit: 200,
            anchor: None,
            anchor_offset: 0,
            username: &auth.username,
            password: &auth.password,
        })
        .await
    {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };

    let mut labels = std::collections::BTreeSet::new();
    for email in &result.emails {
        for label in email.category_labels() {
            labels.insert(label);
        }
    }
    labels.into_iter().collect()
}

/// Create a calendar item via CalDAV.
async fn create_calendar_via_caldav(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    item: &crate::calendar::CalendarItem,
) -> Result<EwsItemRow, Box<Response>> {
    let caldav = state.caldav().map_err(|e| {
        tracing::error!(error = %e, "CalDAV client unavailable");
        Box::new(operation_error_response(
            &EwsAction::CreateItem,
            "ErrorInternalServerError",
            "An internal error occurred",
            StatusCode::INTERNAL_SERVER_ERROR,
        ))
    })?;

    let calendars = caldav
        .find_user_calendars(owner, password.expose_secret())
        .await
        .map_err(|e| {
            tracing::error!(error = %e, owner = %owner, "CalDAV calendar discovery failed");
            Box::new(operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "An internal error occurred while discovering calendars",
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        })?;

    let collection_href = calendars
        .first()
        .ok_or_else(|| {
            Box::new(operation_error_response(
                &EwsAction::CreateItem,
                "ErrorFolderNotFound",
                "No writable calendar collection discovered",
                StatusCode::OK,
            ))
        })?
        .clone();

    let ics = render_ics(item);
    let (href, etag) = caldav
        .put_event(
            &collection_href,
            None,
            &ics,
            owner,
            password.expose_secret(),
            None,
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to save calendar item via CalDAV");
            Box::new(operation_error_response(
                &EwsAction::CreateItem,
                "ErrorInternalServerError",
                "An internal error occurred while saving the item",
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        })?;

    let server_id = generate_server_id(state.cfg.hmac_secret(), &href);
    if let Err(e) = state
        .storage
        .upsert_item_map(owner, &collection_href, &href, &server_id, &item.uid, &etag)
        .await
    {
        tracing::error!(error = %e, owner = %owner, "Failed to persist created item mapping");
        return Err(Box::new(operation_error_response(
            &EwsAction::CreateItem,
            "ErrorInternalServerError",
            "An internal error occurred while saving the item",
            StatusCode::INTERNAL_SERVER_ERROR,
        )));
    }

    Ok(EwsItemRow {
        server_id: server_id.clone(),
        resource_href: href,
        uid: Some(item.uid.clone()),
        caldav_href: Some(collection_href.clone()),
        etag: Some(etag.to_string()),
        updated_at: None,
    })
}

/// Outcome of a failed [`try_jmap_create_calendar`].
///
/// The distinction is load-bearing: once `CalendarEvent/set` has committed,
/// falling back to CalDAV would leave the JMAP copy orphaned AND store a second
/// copy, so only `NotCommitted` may trigger the CalDAV fallback.
enum JmapCreateFailure {
    /// Nothing was stored on the backend — the CalDAV fallback is safe.
    NotCommitted(anyhow::Error),
    /// The event exists on the backend but its mapping could not be persisted
    /// and the event could not be removed again. A retry must not create a
    /// second copy, so the request fails instead of falling back.
    CommittedUnmapped(anyhow::Error),
    /// The write may have been applied but could not be confirmed (lost
    /// reply, unverifiable read-back whose orphan could not be removed).
    /// Falling back to CalDAV could store a second copy, so the request fails
    /// retryably instead.
    Uncertain(anyhow::Error),
}

impl From<anyhow::Error> for JmapCreateFailure {
    fn from(e: anyhow::Error) -> Self {
        Self::NotCommitted(e)
    }
}

/// Persist the mapping for a calendar event this request just created.
///
/// A transient SQLite lock is the realistic failure, so retry briefly before
/// giving up. Returns whether the mapping is durable.
/// Read a JMAP-backed stored calendar event
/// (`jmap://calendar/{account}/{id}`) and return its parsed item plus the ETag
/// the caller should use as the ChangeKey. Any failure is an error, never a
/// deletion: the event may still exist and tombstoning it would erase a live
/// item from the client.
async fn fetch_jmap_calendar_item(
    state: &Arc<AppState>,
    owner: &str,
    password: &str,
    resource_href: &str,
) -> anyhow::Result<(crate::calendar::CalendarItem, String)> {
    let rest = resource_href
        .strip_prefix("jmap://calendar/")
        .ok_or_else(|| anyhow::anyhow!("not a JMAP calendar href"))?;
    let (account_id, event_id) = rest
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("malformed JMAP calendar href"))?;
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("JMAP backend not configured"))?;
    let secret = SecretString::from(password.to_string());
    let (ics, _event_id, etag) = jmap
        .get_calendar_event(account_id, event_id, owner, &secret)
        .await?;
    let item = crate::calendar::parse_ics_event(&ics)
        .ok_or_else(|| anyhow::anyhow!("JMAP event body could not be parsed"))?;
    Ok((item, etag))
}

/// Persist a created calendar item's mapping (retried, because the backend copy
/// is already committed and the id must resolve afterwards).
///
/// `collection_href` is the item's CalDAV COLLECTION (`item_map.caldav_href`),
/// which a later copy/delete resolves the destination from. A JMAP-backed item
/// passes `""` (its `resource_href` is the `jmap://` pseudo-href and its
/// collection is not a CalDAV href); a CalDAV-backed item passes the collection
/// its resource was PUT into.
async fn persist_new_calendar_mapping(
    state: &Arc<AppState>,
    owner: &str,
    collection_href: &str,
    resource_href: &str,
    server_id: &str,
    uid: &str,
    etag: &str,
) -> bool {
    for attempt in 0..3u32 {
        match state
            .storage
            .upsert_item_map(owner, collection_href, resource_href, server_id, uid, etag)
            .await
        {
            Ok(()) => return true,
            Err(e) => {
                tracing::warn!(
                    attempt,
                    error = %e,
                    "Failed to persist a calendar item mapping; retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(
                    20 * u64::from(1u32 << attempt),
                ))
                .await;
            }
        }
    }
    false
}

/// Remove a calendar event whose mapping could not be persisted.
///
/// Compensation, not cleanup: a committed-but-unmapped event makes every
/// client retry create a duplicate. Returns whether the event is confirmed
/// gone.
async fn rollback_unmapped_calendar_event(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    account_id: &str,
    event_id: &str,
) -> bool {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return false;
    };
    match jmap
        .destroy_calendar_events(account_id, &[event_id.to_string()], owner, password)
        .await
    {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                error = %e,
                event_id,
                "Failed to remove a committed calendar event with no mapping; a retry may duplicate it"
            );
            false
        }
    }
}

/// Create a calendar item via JMAP CalendarEvent/set.
async fn try_jmap_create_calendar(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    item: &crate::calendar::CalendarItem,
) -> Result<EwsItemRow, JmapCreateFailure> {
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not available"))?;

    // Ensure JMAP Calendar is supported
    if !jmap.supports_calendar(owner, password).await {
        return Err(JmapCreateFailure::NotCommitted(anyhow!(
            "JMAP Calendar not supported by server"
        )));
    }

    // Get the account ID for calendar operations
    let account_id: String = jmap.get_account_id(owner, password).await?;

    // Discover the primary calendar (first one)
    let calendars = jmap.query_calendars(owner, password).await?;
    let Some(calendar) = calendars.calendars.first() else {
        return Err(JmapCreateFailure::NotCommitted(anyhow!(
            "No calendars available in JMAP"
        )));
    };
    let calendar_id = calendar
        .id
        .as_ref()
        .ok_or_else(|| anyhow!("Calendar lacks an ID"))?;

    // Render iCalendar data from the EWS calendar item
    let ics = render_ics(item);

    // Call CalendarEvent/set (create). A `PayloadDiscarded` failure means the
    // backend accepted the write but stored an empty event — permanently
    // disable the JMAP calendar write path so all subsequent create/update
    // traffic falls back to CalDAV instead of silently losing data.
    let (event_id, uid, etag): (String, String, String) = match jmap
        .set_calendar_event(SetCalendarEventParams {
            account_id: &account_id,
            calendar_id: Some(calendar_id),
            event_id: None,
            ics: &ics,
            username: owner,
            password,
        })
        .await
    {
        Ok(v) => v,
        Err(e) => {
            if e.is_payload_discarded() {
                state.disable_jmap_calendar_writes();
                tracing::error!(
                    target: "ews",
                    error = %e,
                    "JMAP calendar create stored an empty event; disabling JMAP calendar writes for this process"
                );
            }
            if e.may_be_committed() {
                tracing::error!(
                    target: "ews",
                    error = %e,
                    "JMAP calendar create may have committed; refusing the CalDAV fallback"
                );
                return Err(JmapCreateFailure::Uncertain(anyhow::anyhow!("{e}")));
            }
            return Err(JmapCreateFailure::NotCommitted(anyhow!("{}", e)));
        }
    };

    // Construct the server_id and resource_href consistent with JMAP integration
    let server_id = generate_server_id(
        state.cfg.hmac_secret(),
        &format!("jmap:{}:{}", account_id, event_id),
    );
    let resource_href = format!("jmap://calendar/{}/{}", account_id, event_id);

    // Persist mapping. The event is already committed, so a failure here must
    // NOT fall back to the CalDAV create path: either the mapping is made
    // durable, or the event is removed again, or the request fails.
    if !persist_new_calendar_mapping(
        state,
        owner,
        "",
        &resource_href,
        &server_id,
        &item.uid,
        &etag,
    )
    .await
    {
        let removed =
            rollback_unmapped_calendar_event(state, owner, password, &account_id, &event_id).await;
        return Err(if removed {
            JmapCreateFailure::NotCommitted(anyhow!(
                "Failed to persist the calendar item mapping; the created event was removed"
            ))
        } else {
            JmapCreateFailure::CommittedUnmapped(anyhow!(
                "Failed to persist the calendar item mapping and the created event could not be removed"
            ))
        });
    }

    Ok(EwsItemRow {
        server_id: server_id.clone(),
        resource_href,
        uid: Some(if uid.is_empty() {
            item.uid.clone()
        } else {
            uid
        }),
        caldav_href: None,
        etag: Some(etag.to_string()),
        updated_at: None,
    })
}

/// Update a calendar item via CalDAV.
async fn update_calendar_via_caldav(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    stored_item: &EwsItemRow,
    new_item: &crate::calendar::CalendarItem,
    conflict_resolution: &str,
) -> Result<EwsItemRow, Box<Response>> {
    let caldav = state.caldav().map_err(|e| {
        tracing::error!(error = %e, "CalDAV client unavailable");
        Box::new(operation_error_response(
            &EwsAction::UpdateItem,
            "ErrorInternalServerError",
            "An internal error occurred",
            StatusCode::INTERNAL_SERVER_ERROR,
        ))
    })?;

    // Fetch existing event data to merge changes if AutoResolve/AlwaysOverwrite (optimistic concurrency handling)
    let (_existing_ics, existing_etag) = match caldav
        .get_event(&stored_item.resource_href, owner, password.expose_secret())
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "Failed to fetch existing event for update");
            return Err(Box::new(operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "An internal error occurred while fetching the event",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };

    // If we didn't get an etag from GET, try PROPFIND (Stalwart v1.1.0 quirk)
    let etag_for_if_match = match existing_etag {
        Some(etag) => Some(etag),
        None => {
            match caldav
                .get_etag(&stored_item.resource_href, owner, password.expose_secret())
                .await
            {
                Ok(Some(etag)) => Some(etag),
                _ => None,
            }
        }
    };

    // Render the new ICS
    let new_ics = render_ics(new_item);

    // Determine if we should use If-Match header
    // skip_ck_validation is determined based on ConflictResolution upstream; if AlwaysOverwrite/AutoResolve, we skip strong validation
    let skip_ck = matches!(
        conflict_resolution.to_ascii_lowercase().as_str(),
        "alwaysoverwrite" | "autoresolve"
    );

    // Use existing etag for If-Match unless skipping validation
    let if_match_etag = if skip_ck {
        None
    } else {
        etag_for_if_match.as_deref()
    };

    // Perform the PUT. `put_event`'s second parameter is the RESOURCE href
    // (not the collection) and its last is the If-Match condition: passing the
    // etag as the resource made `resolve_resource_url` treat it as a relative
    // path under the collection (creating a duplicate `.ics` when the etag was
    // absent) and dropped the conditional write entirely.
    let (href, new_etag) = caldav
        .put_event(
            stored_item
                .caldav_href
                .as_deref()
                .unwrap_or(&stored_item.resource_href),
            Some(&stored_item.resource_href),
            &new_ics,
            owner,
            password.expose_secret(),
            if_match_etag,
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to update calendar item via CalDAV");
            Box::new(operation_error_response(
                &EwsAction::UpdateItem,
                "ErrorInternalServerError",
                "An internal error occurred while updating the item",
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        })?;

    // Persist new etag and updated_at before constructing EwsItemRow to avoid borrow-checker issues
    let server_id = stored_item.server_id.clone();
    if let Err(e) = state
        .storage
        .upsert_item_map(
            owner,
            stored_item.caldav_href.as_deref().unwrap_or(""),
            &href,
            &server_id,
            &new_item.uid,
            &new_etag,
        )
        .await
    {
        tracing::error!(error = %e, "Failed to upsert item map after CalDAV update");
        // Continue — not fatal for response
    }

    // Build the updated row
    let updated_row = EwsItemRow {
        server_id: server_id.clone(),
        resource_href: href,
        uid: Some(new_item.uid.clone()),
        caldav_href: stored_item.caldav_href.clone(),
        etag: Some(new_etag),
        updated_at: None,
    };

    Ok(updated_row)
}

/// Update a calendar item via JMAP CalendarEvent/set.
async fn try_jmap_update_calendar(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    stored_item: &EwsItemRow,
    new_item: &crate::calendar::CalendarItem,
    _conflict_resolution: &str,
) -> Result<EwsItemRow, anyhow::Error> {
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not available"))?;

    if !jmap.supports_calendar(owner, password).await {
        return Err(anyhow!("JMAP Calendar not supported"));
    }

    // Parse stored resource_href: jmap://calendar/{account_id}/{event_id}
    // The href's account is authoritative — re-deriving it from the session
    // (the primary account) would target a different account for an event that
    // lives in a shared or secondary calendar.
    let href = &stored_item.resource_href;
    if !href.starts_with("jmap://calendar/") {
        return Err(anyhow!("Invalid JMAP resource_href format: {}", href));
    }
    let parts: Vec<&str> = href
        .trim_start_matches("jmap://calendar/")
        .split('/')
        .collect();
    if parts.len() != 2 {
        return Err(anyhow!("Invalid JMAP resource_href parts: {}", href));
    }
    let account_id = parts[0];
    let event_id = parts[1];

    // Render iCalendar
    let ics = render_ics(new_item);

    // set_calendar_event with event_id for update. As with create, a
    // `PayloadDiscarded` failure disables the JMAP write path for the process.
    let (updated_event_id, uid, etag): (String, String, String) = match jmap
        .set_calendar_event(SetCalendarEventParams {
            account_id,
            calendar_id: None, // Not needed for update; we pass event_id
            event_id: Some(event_id),
            ics: &ics,
            username: owner,
            password,
        })
        .await
    {
        Ok(v) => v,
        Err(e) => {
            if e.is_payload_discarded() {
                state.disable_jmap_calendar_writes();
                tracing::error!(
                    target: "ews",
                    error = %e,
                    "JMAP calendar update stored an empty event; disabling JMAP calendar writes for this process"
                );
            }
            return Err(anyhow!("{}", e));
        }
    };

    // The returned event_id should match the input; if empty, use the input
    let final_event_id = if updated_event_id.is_empty() {
        event_id
    } else {
        &updated_event_id
    };

    // Build consistent resource_href and server_id.
    // Preserve the stored ServerId so upsert_item_map targets the EXISTING
    // row rather than creating a duplicate (ON CONFLICT(owner, server_id)).
    // Deriving a new id from `account_id` diverges from the read path's
    // owner-based derivation when account_id != owner, leaving a stale row
    // and a second row with the same resource_href/uid.
    let resource_href = format!("jmap://calendar/{}/{}", account_id, final_event_id);
    let server_id = stored_item.server_id.clone();

    // Upsert mapping
    if let Err(e) = state
        .storage
        .upsert_item_map(owner, "", &resource_href, &server_id, &new_item.uid, &etag)
        .await
    {
        return Err(anyhow!("Failed to upsert item map: {}", e));
    }

    Ok(EwsItemRow {
        server_id,
        resource_href,
        uid: Some(if uid.is_empty() {
            new_item.uid.clone()
        } else {
            uid
        }),
        caldav_href: None,
        etag: Some(etag.to_string()),
        updated_at: None,
    })
}

/// Resolve whether a stored calendar item currently has ATTENDEE lines.
/// Used by DeleteItem scheduling dispatch to decide whether Stalwart would
/// auto-send a CANCEL. Cheaper than re-parsing the full event.
async fn event_has_attendees(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    item: &EwsItemRow,
) -> bool {
    // Prefer the cheaper CalDAV GET when the item has an href, since Stalwart's
    // GET returns the full ICS without scheduling side-effects.
    if let Some(href) = &item.caldav_href
        && !href.is_empty()
    {
        let caldav = match state.caldav() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "No CalDAV client while checking attendees");
                return false;
            }
        };
        match caldav
            .get_event(href, owner, password.expose_secret())
            .await
        {
            Ok((ics, _)) => return ics.lines().any(|l| l.starts_with("ATTENDEE")),
            Err(e) => {
                tracing::warn!(error = %e, "CalDAV GET while checking attendees failed");
            }
        }
    }
    // Fall back to JMAP CalendarEvent/get with the iCalendar property.
    if let Some(jmap) = state.jmap_client.as_ref()
        && item.resource_href.starts_with("jmap://")
    {
        let parts: Vec<&str> = item
            .resource_href
            .trim_start_matches("jmap://calendar/")
            .split('/')
            .collect();
        if let [account_id, event_id] = parts.as_slice()
            && let Ok((ics, _, _)) = jmap
                .get_calendar_event(account_id, event_id, owner, password)
                .await
        {
            return ics.lines().any(|l| l.starts_with("ATTENDEE"));
        }
    }
    false
}

/// Delete a calendar item via CalDAV.
async fn delete_calendar_via_caldav(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    stored_item: &EwsItemRow,
) -> Result<(), Box<Response>> {
    let caldav = state.caldav().map_err(|e| {
        tracing::error!(error = %e, "CalDAV client unavailable");
        Box::new(operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorInternalServerError",
            "An internal error occurred",
            StatusCode::INTERNAL_SERVER_ERROR,
        ))
    })?;

    // Determine the href to DELETE
    let delete_href = if stored_item.resource_href.starts_with("http") {
        &stored_item.resource_href
    } else if let Some(caldav_href) = &stored_item.caldav_href {
        // Might need to combine caldav_href + resource_href
        // For CalDAV items, resource_href is the relative path from caldav_href, or absolute?
        // In current integration, resource_href is the full URL sometimes? We'll treat it carefully.
        // If it's relative (no scheme), we can join to caldav base if needed.
        // Simplify: use caldav.delete_event(href, owner, password)
        caldav_href
    } else {
        return Err(Box::new(operation_error_response(
            &EwsAction::DeleteItem,
            "ErrorItemNotFound",
            "Cannot determine deletion target",
            StatusCode::OK,
        )));
    };

    // If the resource_href is absolute, use that directly; if relative, combine with base
    let final_href = if delete_href.contains("://") {
        delete_href.to_string()
    } else {
        // CalDAV client's delete_event expects full URL? In caldav.rs, delete_event takes href: &str,
        // which may be either absolute or relative; but we also need to supply owner and password.
        // The client will use base_url + href if href is relative.
        delete_href.to_string()
    };

    caldav
        .delete_event(&final_href, owner, password.expose_secret(), None)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "CalDAV delete failed");
            Box::new(operation_error_response(
                &EwsAction::DeleteItem,
                "ErrorInternalServerError",
                "An internal error occurred while deleting the item",
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        })?;

    Ok(())
}

/// Delete a calendar item via JMAP CalendarEvent/set (destroy).
async fn try_jmap_delete_calendar(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    stored_item: &EwsItemRow,
) -> Result<(), anyhow::Error> {
    let jmap = state
        .jmap_client
        .as_ref()
        .ok_or_else(|| anyhow!("JMAP client not available"))?;

    if !jmap.supports_calendar(owner, password).await {
        return Err(anyhow!("JMAP Calendar not supported"));
    }

    // The account is the one recorded in the resource href — the account the
    // event was created in. Re-deriving it from the session (the primary
    // account) would address a different account as soon as the stored event
    // belongs to a shared or secondary calendar.
    let href = &stored_item.resource_href;
    if !href.starts_with("jmap://calendar/") {
        return Err(anyhow!("Invalid JMAP resource_href format: {}", href));
    }
    let parts: Vec<&str> = href
        .trim_start_matches("jmap://calendar/")
        .split('/')
        .collect();
    if parts.len() != 2 {
        return Err(anyhow!("Invalid JMAP resource_href parts: {}", href));
    }
    let account_id = parts[0];
    let event_id = parts[1];

    jmap.destroy_calendar_events(account_id, &[event_id.to_string()], owner, password)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_row(server_id: &str, etag: Option<&str>, updated_at: Option<&str>) -> EwsItemRow {
        EwsItemRow {
            server_id: server_id.to_string(),
            caldav_href: None,
            resource_href: format!("/dav/cal/test/default/{}.ics", server_id),
            uid: Some("test-uid".to_string()),
            etag: etag.map(|s| s.to_string()),
            updated_at: updated_at.map(|s| s.to_string()),
        }
    }

    #[test]
    fn test_changekey_stability_without_updated_at() {
        // Same server_id + etag must produce the same ChangeKey regardless of updated_at.
        // This is the core fix: updated_at is a DB admin timestamp, not a content version.
        let row_a = make_row("ABC123", Some("etag-v1"), Some("2026-01-01T00:00:00Z"));
        let row_b = make_row("ABC123", Some("etag-v1"), Some("2026-06-15T12:00:00Z"));
        let row_c = make_row("ABC123", Some("etag-v1"), None);
        assert_eq!(
            changekey_for_item(&row_a),
            changekey_for_item(&row_b),
            "changekey should not depend on updated_at"
        );
        assert_eq!(
            changekey_for_item(&row_a),
            changekey_for_item(&row_c),
            "changekey should not differ when updated_at is None"
        );
    }

    #[test]
    fn test_xml_escape_escapes_special_characters() {
        // xml_escape escapes &, <, >, ", and ' for safe inclusion in XML.
        // This matches quick_xml::escape::escape behavior.
        assert_eq!(
            xml_escape("a<b>c&d\"e'f").as_ref(),
            "a&lt;b&gt;c&amp;d&quot;e&apos;f"
        );
        assert_eq!(xml_escape("'").as_ref(), "&apos;");
        assert_eq!(xml_escape("\"").as_ref(), "&quot;");
        assert_eq!(xml_escape("&<>'").as_ref(), "&amp;&lt;&gt;&apos;");
    }

    #[test]
    fn test_synthetic_id_is_deterministic() {
        let username = "user@example.com";
        let config_name = "Aliases";

        let mut h1 = Sha256::new();
        h1.update(username.as_bytes());
        h1.update(config_name.as_bytes());
        let digest1 = h1.finalize();
        let id1 = format!("uc-{}", const_hex::encode(&digest1[..12]));

        let mut h2 = Sha256::new();
        h2.update(username.as_bytes());
        h2.update(config_name.as_bytes());
        let digest2 = h2.finalize();
        let id2 = format!("uc-{}", const_hex::encode(&digest2[..12]));

        assert_eq!(id1, id2, "synthetic ID should be deterministic");
    }

    #[test]
    fn test_extract_first_attrs_collects_all_in_order() {
        let xml = r#"<m:GetConversationItems>
            <m:Conversations>
                <t:Conversation><t:ConversationId Id="t1" ChangeKey="ck1"/></t:Conversation>
                <t:Conversation><t:ConversationId Id="t2" ChangeKey="ck2"/></t:Conversation>
            </m:Conversations>
        </m:GetConversationItems>"#;
        assert_eq!(
            extract_first_attrs(xml, b"ConversationId", b"Id"),
            vec!["t1".to_string(), "t2".to_string()]
        );
    }

    #[test]
    fn test_extract_first_attrs_missing_tag_returns_empty() {
        let xml = r#"<m:SomethingElse><t:Other Id="x"/></m:SomethingElse>"#;
        assert!(extract_first_attrs(xml, b"ConversationId", b"Id").is_empty());
    }

    #[test]
    fn test_next_occurrence_start_non_recurring_returns_start() {
        let now = chrono::Utc::now();
        let start = now + chrono::Duration::hours(1);
        let item = crate::calendar::CalendarItem {
            start,
            uid: "uid-1".to_string(),
            ..Default::default()
        };
        // No rrule → the base start is the next (only) occurrence.
        assert_eq!(next_occurrence_start(&item, now), Some(start));
    }

    #[test]
    fn test_next_occurrence_start_recurring_advances_past_now() {
        // A daily recurrence starting long ago must advance to today/forward.
        let now = chrono::Utc::now();
        let start = now - chrono::Duration::days(30);
        let item = crate::calendar::CalendarItem {
            start,
            uid: "uid-daily".to_string(),
            rrule: Some("FREQ=DAILY".to_string()),
            ..Default::default()
        };
        let next = next_occurrence_start(&item, now).expect("an occurrence must be found");
        assert!(
            next >= now,
            "next occurrence must be at/after now: {next:?}"
        );
        // It must be the base start advanced by whole days (ignoring sub-day drift).
        let days = (next - start).num_days();
        assert!(
            days >= 30,
            "daily recurrence should have advanced ~30 days: {days}"
        );
    }

    /// `t:ReminderItemAction` parsing: ActionType/ItemId/NewReminderTime, the
    /// two legal actions only, and one block per action.
    /// A malformed reminder batch is REJECTED rather than applied as its parsed
    /// prefix, and a well-formed one still parses.
    #[test]
    fn parse_reminder_actions_rejects_a_malformed_batch() {
        // The first action is complete; the document breaks afterwards. The
        // parsed prefix must NOT be applied.
        let broken = r#"<PerformReminderAction><ReminderItemActions>
            <t:ReminderItemAction><t:ActionType>Dismiss</t:ActionType>
            <t:ItemId Id="i1"/></t:ReminderItemAction></WrongName>"#;
        assert!(
            parse_reminder_actions(broken).is_err(),
            "a malformed tail must not yield a partially applied batch"
        );
        let ok = r#"<PerformReminderAction><ReminderItemActions>
            <t:ReminderItemAction><t:ActionType>Dismiss</t:ActionType>
            <t:ItemId Id="i1"/></t:ReminderItemAction></ReminderItemActions></PerformReminderAction>"#;
        let actions = parse_reminder_actions(ok).expect("well-formed");
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].item_id, "i1");
    }

    #[test]
    fn test_parse_reminder_actions_matrix() {
        let body = r#"<t:PerformReminderAction>
            <t:ReminderItemActions>
              <t:ReminderItemAction>
                <t:ActionType>Dismiss</t:ActionType>
                <t:ItemId Id="cal-1" ChangeKey="ck" />
              </t:ReminderItemAction>
              <t:ReminderItemAction>
                <t:ActionType>Snooze</t:ActionType>
                <t:ItemId Id="cal-2" />
                <t:NewReminderTime>2026-03-01T10:30:00Z</t:NewReminderTime>
              </t:ReminderItemAction>
            </t:ReminderItemActions>
        </t:PerformReminderAction>"#;
        let actions = parse_reminder_actions(body).expect("well-formed batch");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].item_id, "cal-1");
        assert_eq!(actions[0].dismissal(), Some(true));
        assert_eq!(actions[1].item_id, "cal-2");
        assert_eq!(actions[1].dismissal(), Some(false));
        let now = crate::calendar::parse_datetime("2026-03-01T10:00:00Z").unwrap();
        assert_eq!(
            actions[1].snooze_until(now),
            crate::calendar::parse_datetime("2026-03-01T10:30:00Z").unwrap()
        );
        // An absent or unreadable NewReminderTime falls back to 5 minutes.
        let no_time = ReminderAction {
            action_type: "snooze".to_string(),
            item_id: "cal-3".to_string(),
            change_key: String::new(),
            new_reminder_time: None,
        };
        assert_eq!(
            no_time.snooze_until(now),
            now + chrono::Duration::minutes(5)
        );
        // An unknown action is rejected by `dismissal()` (the handler answers
        // ErrorInvalidRequest instead of acknowledging it).
        let bogus = ReminderAction {
            action_type: "Explode".to_string(),
            item_id: "cal-4".to_string(),
            change_key: String::new(),
            new_reminder_time: None,
        };
        assert_eq!(bogus.dismissal(), None);
    }

    /// A high-frequency series must still surface its IN-WINDOW occurrence:
    /// walking from a fixed lookback would spend the whole occurrence budget
    /// before the window opened (an hourly series over 30 days is 720
    /// occurrences against a 512 budget), which is why the walk starts at the
    /// window and only recorded snoozes are consulted for earlier occurrences.
    #[test]
    fn test_reminder_occurrence_walk_reaches_the_window() {
        let base = crate::calendar::parse_datetime("2026-03-01T00:00:00Z").unwrap();
        let item = crate::calendar::CalendarItem {
            uid: "uid-hourly".to_string(),
            start: base,
            end: base + chrono::Duration::hours(1),
            rrule: Some("FREQ=HOURLY".to_string()),
            reminder: Some(15),
            ..Default::default()
        };
        // The window opens at 08:30 so the 09:00 occurrence's 08:45 reminder is
        // inside it; a 30-day lookback would have consumed the entire 512
        // occurrence budget before ever reaching 20 March.
        let window_start = crate::calendar::parse_datetime("2026-03-20T08:30:00Z").unwrap();
        let window_end = crate::calendar::parse_datetime("2026-03-20T12:00:00Z").unwrap();
        let now = window_start;
        let occurrence = reminder_occurrence_in_window(
            &item,
            "cal-hourly",
            &Default::default(),
            window_start,
            window_end,
            now,
        )
        .expect("the 09:00 occurrence's 08:45 reminder must be in the window");
        assert_eq!(
            occurrence.occurrence_start,
            crate::calendar::parse_datetime("2026-03-20T09:00:00Z").unwrap(),
            "the walk must land on the first in-window occurrence"
        );

        // A SNOOZE from an occurrence BEFORE the window is still surfaced: it is
        // read from the recorded state rather than found by walking.
        let earlier_due = window_start - chrono::Duration::hours(5);
        let mut state = std::collections::HashMap::new();
        state.insert(
            (
                "cal-hourly".to_string(),
                reminder_occurrence_key(earlier_due),
            ),
            Some((window_start + chrono::Duration::minutes(10)).to_rfc3339()),
        );
        let snoozed = reminder_occurrence_in_window(
            &item,
            "cal-hourly",
            &state,
            window_start,
            window_end,
            now,
        )
        .expect("a snoozed earlier occurrence must surface inside the window");
        assert_eq!(
            snoozed.show_at,
            window_start + chrono::Duration::minutes(10)
        );

        // A DISMISSED occurrence stays hidden even when its (would-be) reminder
        // instant falls inside a window that holds no other reminder.
        let tick = |s: &str| crate::calendar::parse_datetime(s).unwrap();
        let (quiet_start, quiet_end) = (tick("2026-03-20T00:05:00Z"), tick("2026-03-20T00:40:00Z"));
        let mut dismissed: std::collections::HashMap<(String, String), Option<String>> =
            std::collections::HashMap::new();
        // The 00:35 occurrence's reminder (due 00:20) would be shown; the
        // dismissal must hide it, and the forward walk finds nothing else.
        dismissed.insert(
            (
                "cal-hourly".to_string(),
                reminder_occurrence_key(tick("2026-03-20T00:20:00Z")),
            ),
            None,
        );
        let hidden = reminder_occurrence_in_window(
            &item,
            "cal-hourly",
            &dismissed,
            quiet_start,
            quiet_end,
            quiet_start,
        );
        assert!(hidden.is_none(), "a dismissed reminder must not resurface");
    }

    /// A recorded action decides whether a computed reminder is shown, and at
    /// which instant.
    #[test]
    fn test_reminder_show_instant_honours_recorded_action() {
        let due = crate::calendar::parse_datetime("2026-03-01T08:45:00Z").unwrap();
        let now = crate::calendar::parse_datetime("2026-03-01T08:50:00Z").unwrap();
        let window_end = crate::calendar::parse_datetime("2026-03-15T00:00:00Z").unwrap();
        // No action recorded: shown at its due time.
        assert_eq!(reminder_show_instant(None, due, now, window_end), Some(due));
        // Dismissed: hidden.
        assert_eq!(
            reminder_show_instant(Some(&None), due, now, window_end),
            None
        );
        // Snoozed into the future (inside the window): shown at the snooze time.
        let snooze = "2026-03-01T09:10:00Z".to_string();
        assert_eq!(
            reminder_show_instant(Some(&Some(snooze.clone())), due, now, window_end),
            Some(crate::calendar::parse_datetime(&snooze).unwrap())
        );
        // Snoozed past the requested window: not shown yet.
        assert_eq!(
            reminder_show_instant(
                Some(&Some("2026-03-20T09:00:00Z".to_string())),
                due,
                now,
                window_end
            ),
            None
        );
        // A snooze instant that already passed re-surfaces the reminder so the
        // client can dismiss it again.
        assert_eq!(
            reminder_show_instant(
                Some(&Some("2026-03-01T08:46:00Z".to_string())),
                due,
                now,
                window_end
            ),
            Some(crate::calendar::parse_datetime("2026-03-01T08:46:00Z").unwrap())
        );
        // An unreadable snooze instant fails open to the original due time.
        assert_eq!(
            reminder_show_instant(Some(&Some("not-a-date".to_string())), due, now, window_end),
            Some(due)
        );
    }

    #[test]
    fn test_parse_reminder_window_defaults_when_absent() {
        let now = chrono::Utc::now();
        let body = r#"<m:GetReminders/>"#;
        let (start, end) = parse_reminder_window(body, now);
        assert!(start < now, "default start should be in the past");
        assert!(end > now, "default end should be in the future");
    }

    #[test]
    fn test_parse_reminder_window_honours_bounds() {
        let now = chrono::Utc::now();
        // Truncate to whole seconds: GetReminders bounds are UTC second-precision
        // date-times, and `format_ews_datetime` drops sub-second components.
        let begin = chrono::DateTime::<Utc>::from_timestamp(
            (now - chrono::Duration::days(2)).timestamp(),
            0,
        )
        .unwrap();
        let end = chrono::DateTime::<Utc>::from_timestamp(
            (now + chrono::Duration::days(3)).timestamp(),
            0,
        )
        .unwrap();
        let body = format!(
            r#"<m:GetReminders><m:BeginTime>{}</m:BeginTime><m:EndTime>{}</m:EndTime></m:GetReminders>"#,
            crate::util::format_ews_datetime(&begin),
            crate::util::format_ews_datetime(&end),
        );
        let (parsed_start, parsed_end) = parse_reminder_window(&body, now);
        assert_eq!(parsed_start, begin);
        assert_eq!(parsed_end, end);
    }

    #[test]
    fn test_parse_reminder_window_accepts_offsetless_datetime() {
        // EWS xs:dateTime permits an offsetless value; the shared parser must
        // accept it (not silently fall back to the default window).
        let now = chrono::Utc::now();
        let begin = chrono::DateTime::<Utc>::from_timestamp(
            (now - chrono::Duration::hours(2)).timestamp(),
            0,
        )
        .unwrap();
        let end = chrono::DateTime::<Utc>::from_timestamp(
            (now + chrono::Duration::hours(2)).timestamp(),
            0,
        )
        .unwrap();
        let fmt = |d: &chrono::DateTime<Utc>| d.format("%Y-%m-%dT%H:%M:%S").to_string();
        let body = format!(
            r#"<m:GetReminders><m:BeginTime>{}</m:BeginTime><m:EndTime>{}</m:EndTime></m:GetReminders>"#,
            fmt(&begin),
            fmt(&end),
        );
        let (parsed_start, parsed_end) = parse_reminder_window(&body, now);
        assert_eq!(parsed_start, begin);
        assert_eq!(parsed_end, end);
    }

    #[test]
    fn test_changekey_changes_with_etag() {
        // Different etag → different ChangeKey (content version changed)
        let row_v1 = make_row("ABC123", Some("etag-v1"), None);
        let row_v2 = make_row("ABC123", Some("etag-v2"), None);
        assert_ne!(
            changekey_for_item(&row_v1),
            changekey_for_item(&row_v2),
            "ChangeKey must differ when etag differs"
        );
    }

    #[test]
    fn test_changekey_changes_with_server_id() {
        // Different server_id → different ChangeKey (different items)
        let row_a = make_row("ID_AAA", Some("etag-v1"), None);
        let row_b = make_row("ID_BBB", Some("etag-v1"), None);
        assert_ne!(
            changekey_for_item(&row_a),
            changekey_for_item(&row_b),
            "ChangeKey must differ when server_id differs"
        );
    }

    #[test]
    fn test_changekey_none_etag() {
        // No etag should still produce a deterministic ChangeKey
        let row = make_row("ABC123", None, None);
        let ck = changekey_for_item(&row);
        assert!(!ck.is_empty(), "ChangeKey must not be empty");
        // Must be 24 hex chars (12 bytes → 24 hex digits)
        assert_eq!(ck.len(), 24, "ChangeKey must be 24 hex characters");
    }

    #[test]
    fn test_changekey_format() {
        let row = make_row("ABC123", Some("etag-v1"), Some("2026-01-01T00:00:00Z"));
        let ck = changekey_for_item(&row);
        assert_eq!(ck.len(), 24, "ChangeKey must be 24 hex characters");
        assert!(
            ck.chars().all(|c| c.is_ascii_hexdigit()),
            "ChangeKey must be hex"
        );
    }

    #[test]
    fn test_find_folder_uses_folder_id_inside_parent_folder_ids() {
        let owner = "user@example.com";
        let calendar_id = folder_id_for(owner, DistinguishedFolder::Calendar);
        let inbox_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        let body = format!(
            r#"<m:FindFolder>
                <m:Restriction>
                    <t:IsEqualTo>
                        <t:FieldURI FieldURI="folder:FolderId" />
                        <t:FieldURIOrConstant>
                            <t:Constant Value="{inbox_id}" />
                        </t:FieldURIOrConstant>
                    </t:IsEqualTo>
                    <t:FolderId Id="{inbox_id}" />
                </m:Restriction>
                <m:ParentFolderIds>
                    <t:FolderId Id="{calendar_id}" />
                </m:ParentFolderIds>
            </m:FindFolder>"#
        );

        assert_eq!(
            requested_find_folder_parent_from_ids(&body, owner),
            DistinguishedFolder::Calendar
        );
        assert_eq!(
            requested_folder_from_ids(&body, owner),
            DistinguishedFolder::Inbox
        );
    }

    #[test]
    fn test_find_folder_uses_distinguished_folder_id_inside_parent_folder_ids() {
        let owner = "user@example.com";
        let inbox_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        let body = format!(
            r#"<m:FindFolder>
                <m:FolderShape>
                    <t:AdditionalProperties>
                        <t:FolderId Id="{inbox_id}" />
                    </t:AdditionalProperties>
                </m:FolderShape>
                <m:ParentFolderIds>
                    <t:DistinguishedFolderId Id="msgfolderroot" />
                </m:ParentFolderIds>
            </m:FindFolder>"#
        );

        assert_eq!(
            requested_find_folder_parent_from_ids(&body, owner),
            DistinguishedFolder::MsgFolderRoot
        );
    }

    #[test]
    fn test_get_user_configuration_uses_distinguished_folder() {
        // Test DistinguishedFolderId path
        let body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
            <s:Body>
                <m:GetUserConfiguration xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
                    <m:UserConfigurationName Name="TestConfig">
                        <t:DistinguishedFolderId Id="inbox" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" />
                    </m:UserConfigurationName>
                </m:GetUserConfiguration>
            </s:Body>
        </s:Envelope>"#;

        let distinguished = extract_first_attr(body, b"DistinguishedFolderId", b"Id");
        assert_eq!(distinguished, Some("inbox".to_string()));
        let folder_id = extract_first_attr(body, b"FolderId", b"Id");
        assert!(folder_id.is_none());
    }

    #[test]
    fn test_distinguished_folder_ids_are_case_insensitive() {
        let owner = "user@example.com";
        let inbox_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        let body = format!(
            r#"<m:FindFolder>
                <m:FolderShape>
                    <t:AdditionalProperties>
                        <t:FolderId Id="{inbox_id}" />
                    </t:AdditionalProperties>
                </m:FolderShape>
                <m:ParentFolderIds>
                    <t:DistinguishedFolderId Id="msgfolderroot" />
                </m:ParentFolderIds>
            </m:FindFolder>"#
        );

        assert_eq!(
            requested_find_folder_parent_from_ids(&body, owner),
            DistinguishedFolder::MsgFolderRoot
        );
    }

    #[test]
    fn test_folder_id_literal_distinguished_name_is_not_resolved_as_distinguished_folder() {
        let owner = "user@example.com";
        let body = r#"<m:GetFolder>
            <m:FolderIds>
                <t:FolderId Id="inbox" />
            </m:FolderIds>
        </m:GetFolder>"#;

        assert_eq!(
            requested_folder_from_ids(body, owner),
            DistinguishedFolder::Calendar
        );
    }

    #[test]
    fn test_find_folder_parent_folder_id_literal_distinguished_name_is_not_resolved() {
        let owner = "user@example.com";
        let body = r#"<m:FindFolder>
            <m:ParentFolderIds>
                <t:FolderId Id="inbox" />
            </m:ParentFolderIds>
        </m:FindFolder>"#;

        assert_eq!(
            requested_find_folder_parent_from_ids(body, owner),
            DistinguishedFolder::Calendar
        );
    }

    #[test]
    fn test_extract_conflict_resolution_always_overwrite() {
        let xml = r#"<UpdateItemType ConflictResolution="AlwaysOverwrite" MessageDisposition="SendOnly"><ItemChanges></ItemChanges></UpdateItemType>"#;
        assert_eq!(
            extract_conflict_resolution(xml).as_deref(),
            Some("alwaysoverwrite")
        );
    }

    #[test]
    fn test_extract_conflict_resolution_never_overwrite() {
        let xml = r#"<UpdateItemType ConflictResolution="NeverOverwrite" MessageDisposition="SendOnly"><ItemChanges></ItemChanges></UpdateItemType>"#;
        assert_eq!(
            extract_conflict_resolution(xml).as_deref(),
            Some("neveroverwrite")
        );
    }

    #[test]
    fn test_extract_conflict_resolution_auto_resolve() {
        let xml = r#"<UpdateItemType ConflictResolution="AutoResolve"><ItemChanges></ItemChanges></UpdateItemType>"#;
        assert_eq!(
            extract_conflict_resolution(xml).as_deref(),
            Some("autoresolve")
        );
    }

    #[test]
    fn test_extract_conflict_resolution_missing() {
        let xml = r#"<UpdateItemType MessageDisposition="SendOnly"><ItemChanges></ItemChanges></UpdateItemType>"#;
        assert_eq!(extract_conflict_resolution(xml), None);
    }

    #[test]
    fn test_extract_conflict_resolution_soap_envelope() {
        // Full SOAP envelope with namespace prefix on UpdateItem
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  ConflictResolution="AlwaysOverwrite"
                  MessageDisposition="SendOnly"
                  SendMeetingInvitationsOrCancellations="SendToNone">
      <m:ItemChanges>
        <t:ItemChange xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
          <t:ItemId Id="ABC" ChangeKey="123" />
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
        assert_eq!(
            extract_conflict_resolution(xml).as_deref(),
            Some("alwaysoverwrite")
        );
    }

    // --- EWS notifications (MS-OXWSNTIF) wire-format tests ---

    #[test]
    fn test_detect_action_recognizes_notification_operations() {
        // Each of the four notification operations must be detected from a SOAP
        // envelope body, with both the `m:` and bare-tag conventions.
        let subscribe = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest/></m:Subscribe>"#;
        assert_eq!(detect_action(subscribe), Some(EwsAction::Subscribe));

        let unsubscribe = r#"<m:Unsubscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:SubscriptionId>abc</m:SubscriptionId></m:Unsubscribe>"#;
        assert_eq!(detect_action(unsubscribe), Some(EwsAction::Unsubscribe));

        let get_events = r#"<m:GetEvents xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:SubscriptionId>abc</m:SubscriptionId></m:GetEvents>"#;
        assert_eq!(detect_action(get_events), Some(EwsAction::GetEvents));

        let streaming = r#"<m:GetStreamingEvents xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:SubscriptionIds/></m:GetStreamingEvents>"#;
        assert_eq!(
            detect_action(streaming),
            Some(EwsAction::GetStreamingEvents)
        );
    }

    #[test]
    fn test_response_message_names_for_notifications() {
        assert_eq!(
            EwsAction::Subscribe.response_message_name(),
            "SubscribeResponseMessage"
        );
        assert_eq!(
            EwsAction::Unsubscribe.response_message_name(),
            "UnsubscribeResponseMessage"
        );
        assert_eq!(
            EwsAction::GetEvents.response_message_name(),
            "GetEventsResponseMessage"
        );
        assert_eq!(
            EwsAction::GetStreamingEvents.response_message_name(),
            "GetStreamingEventsResponseMessage"
        );
    }

    #[test]
    fn test_watermark_round_trip() {
        // encode/decode is a bijection over u64 (server-opaque to the client).
        for seq in [0u64, 1, 42, u64::MAX / 2, u64::MAX] {
            let wm = encode_watermark(seq);
            assert_eq!(decode_watermark(&wm), seq, "round-trip failed for {seq}");
        }
        // Unknown / malformed watermarks degrade gracefully to 0 (treated as
        // "before any event"), never panic.
        assert_eq!(decode_watermark("not-base64!!"), 0);
        assert_eq!(decode_watermark(""), 0);
        assert_eq!(decode_watermark("AAAA"), 0); // wrong length
    }

    #[test]
    fn test_parse_subscription_request_all_folders() {
        let body = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest SubscribeToAllFolders="true"><m:FolderIds/><m:EventTypes><t:EventType>CopiedEvent</t:EventType></m:EventTypes></m:PullSubscriptionRequest></m:Subscribe>"#;
        let parsed = parse_subscription_request(body);
        assert!(parsed.folders.is_none(), "SubscribeToAllFolders=>None");
        let types = parsed.event_types.expect("event types");
        assert_eq!(types, HashSet::from(["CopiedEvent".to_string()]));
    }

    #[test]
    fn test_parse_subscription_request_explicit_folders() {
        let body = r#"<m:PullSubscriptionRequest xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
            <m:FolderIds>
                <t:FolderId Id="inbox-1" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"/>
                <t:DistinguishedFolderId Id="calendar" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"/>
            </m:FolderIds>
            <m:EventTypes>
                <t:EventType>NewMailEvent</t:EventType>
                <t:EventType>CreatedEvent</t:EventType>
            </m:EventTypes>
        </m:PullSubscriptionRequest>"#;
        let parsed = parse_subscription_request(body);
        let folders = parsed.folders.expect("explicit folders");
        assert!(folders.contains("inbox-1"));
        assert!(folders.contains("calendar"));
        let types = parsed.event_types.expect("event types");
        assert!(types.contains("NewMailEvent"));
        assert!(types.contains("CreatedEvent"));
    }

    #[test]
    fn test_render_notification_event_created() {
        let event = NotificationEvent::ItemCreated {
            owner: "alice".to_string(),
            folder_id: "inbox-1".to_string(),
            item_id: "item-1".to_string(),
            change_key: "ck-1".to_string(),
        };
        let xml = render_notification_event(&event, "AAAAAA==", "2026-01-01T00:00:00Z");
        assert!(xml.contains("<t:CreatedEvent>"));
        assert!(xml.contains("<t:Watermark>AAAAAA==</t:Watermark>"));
        assert!(xml.contains("Id=\"item-1\""));
        assert!(xml.contains("ChangeKey=\"ck-1\""));
        assert!(xml.contains("Id=\"inbox-1\""));
    }

    #[test]
    fn test_render_notification_event_deleted_omits_changekey() {
        // DeletedEvent carries no ChangeKey per MS-OXWSNTIF.
        let event = NotificationEvent::ItemDeleted {
            owner: "alice".to_string(),
            folder_id: "inbox-1".to_string(),
            item_id: "item-1".to_string(),
        };
        let xml = render_notification_event(&event, "Wm=", "2026-01-01T00:00:00Z");
        assert!(xml.contains("<t:DeletedEvent>"));
        assert!(!xml.contains("ChangeKey"));
    }

    #[test]
    fn test_render_notification_includes_subscription_id_and_more_events() {
        let events_xml = "<t:CreatedEvent/>";
        let n = render_notification("sub-1", Some("PREV"), true, events_xml);
        assert!(n.contains("<t:SubscriptionId>sub-1</t:SubscriptionId>"));
        assert!(n.contains("<t:PreviousWatermark>PREV</t:PreviousWatermark>"));
        assert!(n.contains("<t:MoreEvents>true</t:MoreEvents>"));
        assert!(n.contains("<t:CreatedEvent/>"));

        let n2 = render_notification("sub-1", None, false, "");
        assert!(!n2.contains("PreviousWatermark"));
        assert!(n2.contains("<t:MoreEvents>false</t:MoreEvents>"));
    }

    // --- subscription-kind detection from XML structure (item 1) ---

    #[test]
    fn test_detect_subscription_request_kind_from_structure() {
        // The default `m:`-prefixed bodies.
        let pull = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest><m:Timeout>30</m:Timeout></m:PullSubscriptionRequest></m:Subscribe>"#;
        assert_eq!(
            detect_subscription_request_kind(pull),
            Some(DetectedSubscriptionRequest::Pull)
        );
        let streaming = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:StreamingSubscriptionRequest/></m:Subscribe>"#;
        assert_eq!(
            detect_subscription_request_kind(streaming),
            Some(DetectedSubscriptionRequest::Streaming)
        );
        let push = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PushSubscriptionRequest><m:URL>http://example/cb</m:URL></m:PushSubscriptionRequest></m:Subscribe>"#;
        assert_eq!(
            detect_subscription_request_kind(push),
            Some(DetectedSubscriptionRequest::Push)
        );

        // Self-closing (empty-element) form: <PullSubscriptionRequest/>.
        let pull_empty = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest/></m:Subscribe>"#;
        assert_eq!(
            detect_subscription_request_kind(pull_empty),
            Some(DetectedSubscriptionRequest::Pull)
        );

        // No request element -> None.
        let bare = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"></m:Subscribe>"#;
        assert_eq!(detect_subscription_request_kind(bare), None);

        // The element name appearing *outside* a Subscribe ancestor must not
        // be mis-detected (structure-based gating).
        let outside = r#"<m:SomethingElse xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest/></m:SomethingElse>"#;
        assert_eq!(detect_subscription_request_kind(outside), None);
    }

    #[test]
    fn test_detect_subscription_request_kind_is_namespace_insensitive() {
        // A different/absent namespace prefix must still be detected because
        // matching is on the local element name, not the raw substring. This is
        // the exact brittleness the review flagged for `body.contains(…)`.
        let pull_alt = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><tns:Subscribe xmlns:tns="urn:something"><tns:PullSubscriptionRequest>
  <tns:Timeout>10</tns:Timeout>
</tns:PullSubscriptionRequest></tns:Subscribe></soap:Body></soap:Envelope>"#;
        assert_eq!(
            detect_subscription_request_kind(pull_alt),
            Some(DetectedSubscriptionRequest::Pull)
        );
        // Whitespace/formatting noise must not misroute detection (would defeat
        // a naïve `body.contains("PullSubscriptionRequest")` that could also
        // accidentally match a stray occurrence in a comment).
        let with_comment = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><!-- not a PullSubscriptionRequest --><m:StreamingSubscriptionRequest/></m:Subscribe>"#;
        assert_eq!(
            detect_subscription_request_kind(with_comment),
            Some(DetectedSubscriptionRequest::Streaming)
        );
    }

    // --- streaming SOAP envelope is well-formed (item 7) ---

    #[test]
    fn test_streaming_header_and_footer_balance_envelope() {
        let header = streaming_header();
        assert!(header.contains("<s:Envelope"));
        assert!(header.contains("<s:Body>"));
        assert!(
            !header.contains("</s:Body>"),
            "header must not pre-close the body"
        );

        let footer = streaming_footer();
        assert!(footer.contains("</s:Body>"));
        assert!(footer.contains("</s:Envelope>"));
        assert!(
            !footer.contains("<s:Envelope"),
            "footer must not reopen an envelope"
        );

        let fragment = streaming_fragment("<t:Notification/>", "", "OK");
        // A non-terminal fragment must not itself open or close the envelope
        // (envelope open/close is owned solely by header/footer).
        assert!(!fragment.contains("<s:Envelope"));
        assert!(!fragment.contains("</s:Envelope>"));
        assert!(
            fragment.contains("<m:GetStreamingEventsResponse"),
            "fragment carries the response element"
        );
        assert!(fragment.contains("ConnectionStatus>OK<"));

        let closed = streaming_fragment("", "", "Closed");
        assert!(closed.contains("ConnectionStatus>Closed<"));

        // header + a fragment + footer must form balanced envelope tags.
        let full = format!("{header}{fragment}{footer}");
        assert_eq!(
            full.matches("<s:Envelope").count(),
            full.matches("</s:Envelope>").count(),
            "envelope open/close balanced"
        );
        assert_eq!(
            full.matches("<s:Body").count(),
            full.matches("</s:Body>").count(),
            "body open/close balanced"
        );
    }

    #[test]
    fn test_persona_fields_use_email_as_deterministic_persona_id() {
        // PersonaId must be the SMTP address (not a random UUID) so GetPersona
        // can round-trip a PersonaId from FindPeople back to the directory entry.
        let contact = Contact {
            display_name: "Alice Example".to_string(),
            email: "alice@example.com".to_string(),
            title: Some("Engineer".to_string()),
            office: None,
            phone: None,
            department: None,
            company: None,
            last_modified: None,
        };
        let xml = persona_fields_from_contact(&contact);
        assert!(
            xml.contains(r#"<t:PersonaId Id="alice@example.com" ChangeKey="01"/>"#),
            "PersonaId should carry the SMTP address: {xml}"
        );
        assert!(xml.contains("<t:DisplayName>Alice Example</t:DisplayName>"));
        assert!(xml.contains("<t:EmailAddress>alice@example.com</t:EmailAddress>"));
        assert!(xml.contains("<t:RoutingType>SMTP</t:RoutingType>"));
        assert!(xml.contains("<t:MailboxType>Mailbox</t:MailboxType>"));
        assert!(xml.contains("<t:PersonaType>Person</t:PersonaType>"));
        // The helper renders fields only; it must not emit a wrapping <t:Persona>.
        assert!(!xml.contains("<t:Persona>"));
    }

    #[test]
    fn test_persona_fields_escape_display_name() {
        let contact = Contact {
            display_name: "A & B <C> \"x\" 'y'".to_string(),
            email: "a@example.com".to_string(),
            title: None,
            office: None,
            phone: None,
            department: None,
            company: None,
            last_modified: None,
        };
        let xml = persona_fields_from_contact(&contact);
        assert!(!xml.contains("<t:DisplayName>A & B <C>"));
        assert!(xml.contains(
            "<t:DisplayName>A &amp; B &lt;C&gt; &quot;x&quot; &apos;y&apos;</t:DisplayName>"
        ));
    }

    #[test]
    fn test_parse_push_subscription_request_extracts_fields() {
        let body = r#"<PushSubscriptionRequest>
            <FolderIds><DistinguishedFolderId Id="inbox"/></FolderIds>
            <EventTypes><EventType>CreatedEvent</EventType></EventTypes>
            <URL>https://client.example.com/callback</URL>
            <StatusFrequency>15</StatusFrequency>
            <CallerData>opaque-token</CallerData>
        </PushSubscriptionRequest>"#;
        let cfg = parse_push_subscription_request(body);
        assert_eq!(cfg.url, "https://client.example.com/callback");
        assert_eq!(cfg.status_frequency_minutes, 15);
        assert_eq!(cfg.caller_data.as_deref(), Some("opaque-token"));
    }

    #[test]
    fn test_parse_push_subscription_request_status_frequency_boundaries() {
        // Missing StatusFrequency falls back to the default of 6 minutes.
        let no_freq = parse_push_subscription_request(
            r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL></PushSubscriptionRequest>"#,
        );
        assert_eq!(no_freq.status_frequency_minutes, 6);

        // Below the lower bound clamps up to 1.
        let below = parse_push_subscription_request(
            r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL><StatusFrequency>0</StatusFrequency></PushSubscriptionRequest>"#,
        );
        assert_eq!(below.status_frequency_minutes, 1);

        // Above the upper bound clamps down to 1440.
        let above = parse_push_subscription_request(
            r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL><StatusFrequency>99999</StatusFrequency></PushSubscriptionRequest>"#,
        );
        assert_eq!(above.status_frequency_minutes, 1440);

        // Non-numeric StatusFrequency falls back to the default.
        let non_numeric = parse_push_subscription_request(
            r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL><StatusFrequency>abc</StatusFrequency></PushSubscriptionRequest>"#,
        );
        assert_eq!(non_numeric.status_frequency_minutes, 6);
    }

    #[test]
    fn test_render_send_notification_status_event_keepalive() {
        let delivery = PushDelivery {
            subscription_id: "sub-id-1".to_string(),
            url: "https://client.example.com/callback".to_string(),
            caller_data: None,
            watermark: 7,
            events: Vec::new(),
        };
        let xml = render_send_notification(&delivery);
        assert!(xml.contains("<m:SendNotification"));
        assert!(xml.contains("<m:SendNotificationResponseMessage"));
        assert!(xml.contains("<t:SubscriptionId>sub-id-1</t:SubscriptionId>"));
        assert!(xml.contains("<t:StatusEvent>"));
        assert!(!xml.contains("<t:CreatedEvent>"));
    }

    #[test]
    fn test_render_send_notification_created_event() {
        let delivery = PushDelivery {
            subscription_id: "sub-id-2".to_string(),
            url: "https://client.example.com/callback".to_string(),
            caller_data: None,
            watermark: 0,
            events: vec![(
                crate::notifications::NotificationEvent::ItemCreated {
                    owner: "alice".to_string(),
                    folder_id: "inbox".to_string(),
                    item_id: "item-123".to_string(),
                    change_key: "ck-1".to_string(),
                },
                1,
            )],
        };
        let xml = render_send_notification(&delivery);
        assert!(xml.contains("<t:CreatedEvent>"));
        assert!(xml.contains("<t:SubscriptionId>sub-id-2</t:SubscriptionId>"));
        assert!(xml.contains("Id=\"item-123\""));
        assert!(!xml.contains("<t:StatusEvent>"));
    }

    #[test]
    fn test_is_internal_ip_classifies_ranges() {
        use std::net::{Ipv4Addr, Ipv6Addr};

        // Internal IPv4 addresses must be blocked.
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))); // 127.0.0.1
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        )))); // link-local metadata
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)))); // CGNAT
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
        assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))); // documentation

        // Public IPv4 addresses must be allowed.
        assert!(!is_internal_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_internal_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));

        // Internal IPv6 ranges must be blocked.
        assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::LOCALHOST))); // ::1
        assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED))); // ::
        assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::new(
            0xfc00, 0, 0, 0, 0, 0, 0, 1
        )))); // unique-local
        assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::new(
            0xfe80, 0, 0, 0, 0, 0, 0, 1
        )))); // link-local
        assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::new(
            0x2001, 0x0db8, 0, 0, 0, 0, 0, 1
        )))); // documentation

        // IPv4-mapped loopback (::ffff:127.0.0.1) must be blocked.
        let mapped = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001);
        assert!(is_internal_ip(IpAddr::V6(mapped)));

        // A public IPv6 address must be allowed.
        assert!(!is_internal_ip(IpAddr::V6(Ipv6Addr::new(
            0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111
        ))));
    }

    #[tokio::test]
    async fn test_validate_push_callback_url_ssrf() {
        // Loopback must be rejected.
        assert!(
            validate_push_callback_url("http://127.0.0.1:8080/cb")
                .await
                .is_err()
        );
        assert!(
            validate_push_callback_url("http://localhost/cb")
                .await
                .is_err()
        );
        // Link-local metadata endpoint must be rejected.
        assert!(
            validate_push_callback_url("http://169.254.169.254/latest/meta-data/")
                .await
                .is_err()
        );
        // Embedded credentials must be rejected.
        assert!(
            validate_push_callback_url("http://user:pass@example.com/cb")
                .await
                .is_err()
        );
        // Unsupported scheme must be rejected.
        assert!(
            validate_push_callback_url("ftp://example.com/cb")
                .await
                .is_err()
        );
        // A hostless URL must be rejected.
        assert!(validate_push_callback_url("http://").await.is_err());

        // A public IP literal with http(s) must be accepted (unless the test
        // environment cannot reach/resolve it, which IP literals avoid).
        assert!(
            validate_push_callback_url("https://8.8.8.8/cb")
                .await
                .is_ok(),
            "a public address should be accepted"
        );
    }

    /// In-memory AppState with email enabled and JMAP pointed at an
    /// unroutable loopback endpoint — enough to pass the meeting-response
    /// gates and drive the RSVP pipeline deterministically into a backend
    /// failure.
    async fn meeting_test_state() -> Arc<crate::models::AppState> {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
    }

    fn meeting_auth() -> AuthContext {
        AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        }
    }

    /// `MarkAsJunk`'s `MoveItem` attribute is `use="required"`
    /// ([MS-OXWSCORE] §3.1.4.1.3.2): an absent attribute is a malformed
    /// request and must not move (or even look up) anything, while an explicit
    /// `false` is the unsupported classify-only mode.
    #[tokio::test]
    async fn mark_as_junk_rejects_missing_or_false_move_item() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let body = |attrs: &str| {
            format!(
                r#"<m:MarkAsJunk {attrs}><m:ItemIds><t:ItemId Id="em-1"/></m:ItemIds></m:MarkAsJunk>"#
            )
        };

        let resp = handle_mark_as_junk(&state, &auth, &body(r#"IsJunk="true""#)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        assert!(
            text.contains("MarkAsJunk requires the MoveItem attribute"),
            "{text}"
        );

        let resp =
            handle_mark_as_junk(&state, &auth, &body(r#"IsJunk="true" MoveItem="false""#)).await;
        let text = response_body(resp).await;
        assert!(
            text.contains("MarkAsJunk without MoveItem=true is not supported"),
            "{text}"
        );
    }

    async fn response_body(resp: Response) -> String {
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("response body");
        String::from_utf8_lossy(&body).into_owned()
    }

    /// §16: an EWS SyncState cursor below the pruned journal floor has had
    /// part of its window deleted and must be rejected with
    /// ErrorInvalidSyncStateData so the client re-primes, rather than resume
    /// across a re-keyed gap.
    #[tokio::test]
    async fn sync_folder_items_rejects_pruned_sync_state() {
        let state = meeting_test_state().await;
        let owner = owner_from_username("user@example.com");

        // Journal a couple of rows so pruning has something to floor on.
        for i in 0..3 {
            state
                .storage
                .upsert_item_map(
                    owner,
                    &format!("http://cal/{i}"),
                    "calendar/",
                    &format!("cal-{i}"),
                    &format!("uid-{i}"),
                    "e",
                )
                .await
                .expect("journal upsert");
        }
        // A device watermark lets the pruner remove everything up to id 3.
        state
            .storage
            .set_sync_key(owner, "1::dev", "k", Some("seq:3"))
            .await
            .expect("watermark");
        assert_eq!(state.storage.prune_change_journal(owner).await.unwrap(), 3);

        // A cursor from below the floor is stale.
        let stale_state = encode_sync_state_cursor(1, 1);
        let body = format!(
            r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:SyncState>{}</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#,
            stale_state
        );
        let resp = handle_sync_folder_items(&state, &meeting_auth(), &body).await;
        let text = response_body(resp).await;
        assert!(
            text.contains("ErrorInvalidSyncStateData"),
            "a pruned SyncState must force a re-prime: {text}"
        );

        // A null SyncState (fresh prime) is not rejected as stale — it is
        // allowed to proceed to the backend read (which fails only because the
        // test's JMAP/CalDAV endpoint is unreachable, not because of pruning).
        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:SyncState></m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;
        assert!(
            !text.contains("ErrorInvalidSyncStateData"),
            "a null SyncState must not be rejected as stale: {text}"
        );

        // A STALE GATEWAY-PERSISTED cursor (below the pruned floor) with a null
        // request must likewise not be rejected: `ews_sync_state` is outside the
        // pruning floor scan, so rejecting it would spin an unrecoverable
        // re-prime loop. The handler must instead take the snapshot-prime path.
        let folder_id = folder_id_for_owner(owner);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, &encode_sync_state_cursor(1, 1))
            .await
            .expect("persist stale cursor");
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;
        assert!(
            !text.contains("ErrorInvalidSyncStateData"),
            "a stale persisted cursor must re-prime, not be rejected as stale: {text}"
        );
    }
    // ---- EWS calendar item timezone render↔parse round-trip (§14) ----

    /// §14 both-directions proof at the EWS wire level: rendering a stored
    /// IANA zone emits `<t:StartTimeZone Id="…" Name="…"/>` where Id is the
    /// Windows registry id, Name is the SAME variant's display description
    /// (Exchange's own attribute form — Id and Name are always a matched
    /// pair, never two independently-resolved zones), and parsing that
    /// fragment back resolves to the SAME IANA id with the instant preserved.
    /// Berlin/Amsterdam relative-DST zones are §14's named breakage point and
    /// are covered explicitly.
    #[test]
    fn ews_calendar_item_timezone_renders_and_parses_back_to_same_iana() {
        use chrono::TimeZone as _;

        let amp = "\u{26}";
        for zone in ["America/Los_Angeles", "Europe/Berlin", "Europe/Amsterdam"] {
            let item = crate::calendar::CalendarItem {
                uid: format!("ews-tz-{zone}"),
                subject: "TZ round trip".to_string(),
                start: chrono::Utc.with_ymd_and_hms(2025, 7, 1, 16, 0, 0).unwrap(),
                end: chrono::Utc.with_ymd_and_hms(2025, 7, 1, 17, 0, 0).unwrap(),
                all_day: false,
                timezone: Some(zone.to_string()),
                ..Default::default()
            };
            let xml = render_ews_calendar_item_xml_with_shape(
                &format!("id-{zone}"),
                "ck",
                &item,
                ItemShape::AllProperties,
                false,
                None,
            );

            let (win, display) = crate::timezone::iana_to_windows_timezone_pair(zone)
                .unwrap_or_else(|| panic!("{zone}: no Windows Id/Name pair"));
            let id_attr = format!(
                r#"<t:StartTimeZone Id="{}" Name="{}"/>"#,
                xml_escape(&win),
                xml_escape(&display)
            );
            assert!(
                xml.contains(&id_attr),
                "{zone}: StartTimeZone must pair Id with the same variant's description:\n{xml}"
            );
            assert!(
                xml.contains(&format!(r#"<t:MeetingTimeZone TimeZoneName="{win}"/>"#)),
                "{zone}: MeetingTimeZone carries the Windows registry id:\n{xml}"
            );

            // Name escaping: the US/Canada description's ampersand must be
            // XML-escaped on the wire.
            if display.contains(amp) {
                let esc = format!(r#"Name="{}""#, display.replace(amp, "\u{26}amp;"));
                assert!(
                    xml.contains(&esc),
                    "{zone}: description ampersand must be escaped:\n{xml}"
                );
                assert!(
                    !xml.contains(&format!(r#"Name="{display}""#)),
                    "{zone}: raw ampersand leaked into an attribute:\n{xml}"
                );
            }

            // Parse the rendered fragment back: same zone, same instant. The
            // fragment travels inside the EWS envelope (whose root declares
            // xmlns:t), so declare it for the standalone parse.
            let wrapped = format!(
                "<m:Items xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\">{xml}</m:Items>"
            );
            let round = crate::calendar::parse_ews_calendar_item(&wrapped)
                .unwrap_or_else(|e| panic!("{zone}: re-parse failed: {e}"));
            // Windows zones are coarser than IANA ids (Amsterdam and Berlin
            // share "W. Europe Standard Time"), so the reverse resolution is
            // the canonical representative of the Windows zone — assert the
            // round-trip lands exactly there.
            let expected = crate::timezone::windows_timezone_name_to_iana(&win)
                .unwrap_or_else(|| panic!("{zone}: Windows id {win} resolves to no IANA id"));
            assert_eq!(
                round.timezone.as_deref(),
                Some(expected.as_str()),
                "{zone}: StartTimeZone round-trip mismatch:\n{xml}"
            );
            assert_eq!(round.start, item.start, "{zone}: start instant drifted");
            assert_eq!(round.end, item.end, "{zone}: end instant drifted");
            // §14 no-offset-drift guarantee: the original zone and the
            // round-tripped zone must prescribe identical offsets across the
            // year (DST windows included), so recurring-expansion and naive
            // re-localization are indistinguishable between the two.
            let orig_tz: chrono_tz::Tz = zone.parse().expect("valid IANA");
            let round_tz: chrono_tz::Tz = expected.parse().expect("valid IANA");
            for m in [1u32, 4, 7, 10] {
                let ndt = chrono::NaiveDate::from_ymd_opt(2025, m, 15)
                    .and_then(|d| d.and_hms_opt(12, 0, 0))
                    .expect("sample date");
                use chrono::Offset as _;
                let o = |tz: chrono_tz::Tz| {
                    ndt.and_local_timezone(tz)
                        .earliest()
                        .map(|dt| dt.offset().fix().local_minus_utc())
                };
                assert_eq!(
                    o(orig_tz),
                    o(round_tz),
                    "{zone} vs {expected}: offset drift in month {m}"
                );
            }
        }
    }

    /// Pins the exact human-readable display description for one zone so a
    /// `windows-timezones` description change (or a ladder regression that
    /// resolves a different variant) is caught: Outlook renders this string
    /// in its timezone picker.
    #[test]
    fn ews_calendar_item_starttimezone_name_is_windows_display_description() {
        use chrono::TimeZone as _;

        let item = crate::calendar::CalendarItem {
            uid: "ews-tz-pacific".to_string(),
            subject: "Pacific".to_string(),
            start: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap(),
            timezone: Some("America/Los_Angeles".to_string()),
            ..Default::default()
        };
        let xml = render_ews_calendar_item_xml_with_shape(
            "id",
            "ck",
            &item,
            ItemShape::AllProperties,
            false,
            None,
        );
        assert!(
            xml.contains(
                "<t:StartTimeZone Id=\"Pacific Standard Time\" Name=\"(UTC-08:00) Pacific Time (US \u{26}amp; Canada)\"/>"
            ),
            "StartTimeZone must carry Exchange's own Id+description pair:\n{xml}"
        );
        assert!(
            xml.contains(
                "<t:EndTimeZone Id=\"Pacific Standard Time\" Name=\"(UTC-08:00) Pacific Time (US \u{26}amp; Canada)\"/>"
            ),
            "EndTimeZone must carry the same pair:\n{xml}"
        );
    }

    // ---- GetServerTimeZones ([MS-OXWSGTZ] §3.1.4.1.3.3) ----

    #[tokio::test]
    async fn get_server_time_zones_full_includes_pacific_definition_with_dst() {
        let resp = handle_get_server_time_zones("<m:GetServerTimeZones/>").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        assert!(text.contains("<m:GetServerTimeZonesResponseMessage ResponseClass=\"Success\">"));
        assert!(text.contains("<m:ResponseCode>NoError</m:ResponseCode>"));
        assert!(text.contains("<m:TimeZoneDefinitions>"));
        let pacific = text
            .split("<t:TimeZoneDefinition ")
            .find(|chunk| chunk.starts_with("Id=\"Pacific Standard Time\""))
            .expect("Pacific Standard Time definition present");
        // Standard period bias is PT8H ([MS-OXWSGTZ] §4 sign convention:
        // UTC-9 Alaska is PT9H, so UTC-8 Pacific is PT8H).
        assert!(
            pacific.contains(r#"<t:Period Bias="PT8H" Name="Standard""#),
            "Pacific standard period must be PT8H:\n{pacific}"
        );
        assert!(
            pacific.contains(r#"<t:Period Bias="PT7H" Name="Daylight""#),
            "Pacific daylight period must be PT7H:\n{pacific}"
        );
        assert!(
            pacific.contains("<t:Month>3</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek><t:Occurrence>2</t:Occurrence>"),
            "US DST starts the 2nd Sunday of March:\n{pacific}"
        );
        assert!(
            pacific.contains("<t:Month>11</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek><t:Occurrence>1</t:Occurrence>"),
            "US DST ends the 1st Sunday of November:\n{pacific}"
        );
        assert!(
            pacific.contains(r#"<t:TransitionsGroup Id="0">"#),
            "definition must carry a transitions group"
        );
        assert!(
            pacific.contains("<t:Transition><t:To Kind=\"Group\">0</t:To></t:Transition>"),
            "the group must be referenced from the transitions list"
        );
    }

    #[tokio::test]
    async fn get_server_time_zones_names_only_omits_periods() {
        let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones ReturnFullTimeZoneData="false"/>"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        assert!(
            !text.contains("<t:Periods>"),
            "names-only responses must not carry Periods:\n{text}"
        );
        assert!(
            !text.contains("<t:TransitionsGroups>"),
            "names-only responses must not carry TransitionsGroups:\n{text}"
        );
        assert!(
            text.contains(r#"<t:TimeZoneDefinition Id="Pacific Standard Time" Name="(UTC-08:00) Pacific Time (US &amp; Canada)"></t:TimeZoneDefinition>"#),
            "names-only entries are attribute-only elements:\n{text}"
        );
    }

    #[tokio::test]
    async fn get_server_time_zones_names_only_accepts_every_xs_boolean_false_form() {
        // `ReturnFullTimeZoneData` is an xs:boolean ([MS-OXWSGTZ]
        // §3.1.4.1.3.3), whose lexical false forms are `false` and `0`. The
        // attribute is parsed as a real XML attribute (Outlook always sends
        // namespace-declared SOAP), so whitespace-padded values, single
        // quotes, and either lexical form all select the names-only shape;
        // a request with no attribute (or a value that is not a valid false
        // spelling, like `FALSE` or `no`) serves FULL data, the spec's
        // default.
        for body in [
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="false"/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData='false'/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="0"/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="  false  "/>"#,
            concat!(
                r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
                r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" ReturnFullTimeZoneData="false">"#,
                r#"<m:Ids><t:Id>Alaskan Standard Time</t:Id></m:Ids>"#,
                r#"</m:GetServerTimeZones>"#
            ),
        ] {
            assert!(
                get_server_time_zones_wants_names_only(body),
                "{body}: helper must see names-only"
            );
            let resp = handle_get_server_time_zones(body).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let text = response_body(resp).await;
            assert!(
                !text.contains("<t:Periods>"),
                "{body}: every xs:boolean false spelling must select names-only:\n{text}"
            );
        }

        for body in [
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="true"/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="1"/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="FALSE"/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="no"/>"#,
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"/>"#,
        ] {
            let resp = handle_get_server_time_zones(body).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let text = response_body(resp).await;
            assert!(
                text.contains("<t:Periods>"),
                "{body}: only valid false spellings select names-only; everything else is full data:\n{text}"
            );
        }
    }

    #[tokio::test]
    async fn get_server_time_zones_requested_ids_filter_in_order() {
        let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:Ids>
                 <t:Id>W. Europe Standard Time</t:Id>
                 <t:Id>Pacific Standard Time</t:Id>
               </m:Ids></m:GetServerTimeZones>"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        let west = text.find(r#"Id="W. Europe Standard Time""#);
        let pacific = text.find(r#"Id="Pacific Standard Time""#);
        assert!(west.is_some(), "W. Europe definition missing:\n{text}");
        assert!(pacific.is_some(), "Pacific definition missing:\n{text}");
        assert!(
            west.unwrap() < pacific.unwrap(),
            "definitions must follow request order"
        );
        // Exactly the two requested ids.
        let count = text.matches("<t:TimeZoneDefinition ").count();
        assert_eq!(count, 2, "only the requested ids may appear:\n{text}");
    }

    #[tokio::test]
    async fn get_server_time_zones_unknown_id_is_silently_dropped() {
        let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:Ids>
                 <t:Id>No Such Time Zone</t:Id>
                 <t:Id>Pacific Standard Time</t:Id>
               </m:Ids></m:GetServerTimeZones>"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        assert!(
            text.contains(r#"<m:ResponseCode>NoError</m:ResponseCode>"#),
            "unrecognized ids are skipped, not errors:\n{text}"
        );
        let count = text.matches("<t:TimeZoneDefinition ").count();
        assert_eq!(count, 1, "only the recognized id appears:\n{text}");
    }

    #[tokio::test]
    async fn get_server_time_zones_serves_every_windows_zone() {
        use strum::IntoEnumIterator;
        use windows_timezones::WindowsTimezone;

        let resp = handle_get_server_time_zones("<m:GetServerTimeZones/>").await;
        let text = response_body(resp).await;
        let served = text.matches("<t:TimeZoneDefinition ").count();
        let total = WindowsTimezone::iter().count();
        assert_eq!(
            served, total,
            "every Windows zone must be served (expected {total}, served {served})"
        );
        // Every served definition is well-formed: the names-only set must
        // still render one element per zone with an Id and a Name.
        for variant in WindowsTimezone::iter() {
            assert!(
                text.contains(&format!(r#"Id="{}""#, variant.name())),
                "missing definition for {}",
                variant.name()
            );
        }
    }

    #[tokio::test]
    async fn get_server_time_zones_definition_matches_eas_blob_for_same_zone() {
        // Cross-transport §14 proof: the EWS TimeZoneDefinition's periods
        // and the EAS TZI blob describe the SAME zone boundaries — Pacific
        // standard PT8H / daylight PT7H, DST 2nd-Sunday March 02:00,
        // standard 1st-Sunday November 02:00.
        let blob = crate::timezone::iana_to_eas_timezone_blob("America/Los_Angeles")
            .expect("Pacific blob");
        let decoded = crate::timezone::decode_eas_timezone_blob(&blob).expect("decodes");
        assert_eq!(decoded.bias, 480);
        assert_eq!(decoded.daylight_bias, -60);
        let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:Ids><t:Id>Pacific Standard Time</t:Id></m:Ids></m:GetServerTimeZones>"#,
        )
        .await;
        let text = response_body(resp).await;
        assert!(text.contains(r#"<t:Period Bias="PT8H" Name="Standard""#));
        assert!(text.contains(r#"<t:Period Bias="PT7H" Name="Daylight""#));
        assert!(text.contains("<t:TimeOffset>PT2H</t:TimeOffset>"));
    }

    /// A CreateItem whose Items carry an object that is none of the three
    /// meeting-response types is rejected up front with 400.
    #[tokio::test]
    async fn meeting_response_object_unrecognized_is_rejected() {
        let state = meeting_test_state().await;
        let body = r#"<m:CreateItem><m:Items><t:FooItem/></t:Items></m:CreateItem>"#;
        let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let text = response_body(resp).await;
        assert!(text.contains("ErrorInvalidRequest"), "{text}");
    }

    /// [MS-OXWSMTGS]: the response object must reference the meeting-request
    /// message; a missing ReferenceItemId is a schema violation.
    #[tokio::test]
    async fn meeting_response_object_requires_reference_item_id() {
        let state = meeting_test_state().await;
        let body = r#"<m:CreateItem><m:Items><t:AcceptItem/></t:Items></m:CreateItem>"#;
        let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let text = response_body(resp).await;
        assert!(text.contains("ErrorSchemaValidation"), "{text}");
    }

    /// The full pipeline must be wired: AcceptItem with a reference id
    /// resolves through JMAP, fails against the unroutable backend, and maps
    /// ResolveFailure::ServerError to ErrorInternalServerError — not a panic,
    /// a bare 500 body, or a success response.
    #[tokio::test]
    async fn meeting_response_object_backend_failure_maps_to_internal_error() {
        let state = meeting_test_state().await;
        let body = r#"<m:CreateItem><m:Items><t:AcceptItem><t:ReferenceItemId Id="em-anything" ChangeKey="ck"/></t:AcceptItem></t:Items></m:CreateItem>"#;
        let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = response_body(resp).await;
        assert!(text.contains("ErrorInternalServerError"), "{text}");
        // EWS error semantics: a ResponseClass="Error" ResponseMessage in a
        // well-formed SOAP envelope (not a bare text body).
        assert!(text.contains(r#"ResponseClass="Error""#), "{text}");
    }

    /// With email disabled the meeting-response objects fail fast with a
    /// Forbidden gate — no pipeline access at all.
    #[tokio::test]
    async fn meeting_response_object_requires_email_enabled() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            email_enabled: false,
            jmap_base: "http://127.0.0.1:1".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
        let body = r#"<m:CreateItem><m:Items><t:AcceptItem><t:ReferenceItemId Id="em-anything" ChangeKey="ck"/></t:AcceptItem></t:Items></m:CreateItem>"#;
        let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let text = response_body(resp).await;
        assert!(text.contains("Email operations are not enabled"), "{text}");
    }

    /// The reply Body of a meeting response object is read from the response
    /// object's own XML block. In a full SOAP request the envelope's
    /// `<s:Body>` shares the `Body` local name, so the unscoped text scan
    /// swallows the envelope: when the object carries no `t:Body`, every
    /// stray text node in the envelope becomes the "reply body" of the email.
    #[test]
    fn meeting_reply_body_is_scoped_to_the_response_object() {
        // The attendee typed a reply — scoped extraction finds it.
        let soap_with_reply = concat!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">"#,
            r#"<s:Header><t:RequestServerVersion Version="Exchange2013"/></s:Header>"#,
            r#"<s:Body><m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">"#,
            r#"<m:Items><t:AcceptItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
            r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
            r#"<t:Body BodyType="Text">Will be there!</t:Body>"#,
            r#"</t:AcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
        );
        let block = extract_first_tag_block(soap_with_reply, b"AcceptItem").expect("block");
        assert!(block.starts_with("<t:AcceptItem"));
        assert!(block.ends_with("</t:AcceptItem>"));
        assert_eq!(
            extract_first_tag_text(&block, b"Body").as_deref(),
            Some("Will be there!")
        );

        // No reply Body typed: the unscoped scan still "finds" a Body — the
        // envelope's s:Body, aggregating its textual content (here the
        // proposal timestamps) into a bogus reply text. The scoped scan
        // correctly yields None, so the pipeline renders its default text.
        let soap_without_reply = concat!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">"#,
            r#"<s:Body><m:CreateItem>"#,
            r#"<m:Items><t:TentativelyAcceptItem>"#,
            r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
            r#"<t:ProposedStart>2026-07-10T12:00:00Z</t:ProposedStart>"#,
            r#"<t:ProposedEnd>2026-07-10T13:00:00Z</t:ProposedEnd>"#,
            r#"</t:TentativelyAcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
        );
        let leaked =
            extract_first_tag_text(soap_without_reply, b"Body").expect("unscoped matches s:Body");
        assert!(
            leaked.contains("2026-07-10T12:00:00Z"),
            "unscoped scan leaks envelope text: {leaked}"
        );
        let block = extract_first_tag_block(soap_without_reply, b"TentativelyAcceptItem")
            .expect("tentative block");
        assert_eq!(
            extract_first_tag_text(&block, b"Body").filter(|t| !t.trim().is_empty()),
            None,
            "scoped scan must not treat the envelope as the reply Body"
        );
    }

    /// Without a reply Body (or with a whitespace-only one) the handler passes
    /// `None` and the RSVP pipeline renders its default reply text — a blank
    /// `t:Body` element must never surface as an empty email body.
    #[test]
    fn meeting_reply_body_absent_or_blank_yields_none() {
        let soap_without_body = concat!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>"#,
            r#"<m:CreateItem><m:Items><t:AcceptItem>"#,
            r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
            r#"</t:AcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
        );
        let none_block = extract_first_tag_block(soap_without_body, b"AcceptItem").expect("block");
        assert_eq!(
            extract_first_tag_text(&none_block, b"Body").filter(|t| !t.trim().is_empty()),
            None
        );

        let soap_blank_body = concat!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>"#,
            r#"<m:CreateItem><m:Items><t:AcceptItem>"#,
            r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
            r#"<t:Body BodyType="Text">   </t:Body>"#,
            r#"</t:AcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
        );
        let blank_block = extract_first_tag_block(soap_blank_body, b"AcceptItem").expect("block");
        assert_eq!(
            extract_first_tag_text(&blank_block, b"Body").filter(|t| !t.trim().is_empty()),
            None
        );
    }

    /// The response-object block extraction is nesting-aware: a same-name
    /// descendant is content, not a terminator, and the TentativelyAcceptItem
    /// decision picks its own tag — the `AcceptItem` local name must not
    /// match it.
    #[test]
    fn extract_first_tag_block_matches_local_names_nesting_aware() {
        let xml = concat!(
            r#"<m:CreateItem><m:Items><t:TentativelyAcceptItem>"#,
            r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
            r#"<t:Body BodyType="Text">Maybe</t:Body>"#,
            r#"</t:TentativelyAcceptItem></m:Items></m:CreateItem>"#,
        );
        let block =
            extract_first_tag_block(xml, b"TentativelyAcceptItem").expect("tentative block");
        assert_eq!(
            extract_first_tag_text(&block, b"Body").as_deref(),
            Some("Maybe")
        );
        // The shorter response-object name must not match the longer one.
        assert!(extract_first_tag_block(xml, b"AcceptItem").is_none());

        // Nesting: an element with a same-named child spans both.
        let nested = "<a:Body>outer <a:Body>inner</a:Body> tail</a:Body>";
        let block = extract_first_tag_block(nested, b"Body").expect("nested block");
        assert_eq!(block, nested);
        assert!(extract_first_tag_block(nested, b"Nothing").is_none());

        // Self-closing match: the block is the empty element itself.
        let self_closed = "<m:Items><t:AcceptItem/></m:Items>";
        assert_eq!(
            extract_first_tag_block(self_closed, b"AcceptItem").as_deref(),
            Some("<t:AcceptItem/>")
        );

        // Unterminated document: no block, not a panic.
        let unterminated = "<m:Items><t:AcceptItem><t:Body>x</t:Body>";
        assert!(extract_first_tag_block(unterminated, b"AcceptItem").is_none());
    }

    /// The SOAP faultcode is derived from the HTTP status: server-side for a
    /// 5xx, client-side for a 4xx error.
    #[tokio::test]
    async fn soap_fault_derives_faultcode_from_status() {
        // 5xx is server-side; everything else is the client's request.
        let server = soap_fault(
            "ErrorInternalServerError",
            "boom",
            StatusCode::INTERNAL_SERVER_ERROR,
        );
        let body = axum::body::to_bytes(server.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("<faultcode>s:Server</faultcode>"),
            "a 5xx fault must be s:Server"
        );

        let client = soap_fault("ErrorInvalidRequest", "bad", StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(client.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("<faultcode>s:Client</faultcode>"),
            "a 4xx fault must remain s:Client"
        );
    }

    #[tokio::test]
    async fn handle_returns_retryable_fault_when_auth_backend_is_down() {
        let state = meeting_test_state().await;
        let mut headers = HeaderMap::new();
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode("user@example.com:pw");
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https"),
        );
        let body = r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><GetFolder xmlns="http://schemas.microsoft.com/exchange/services/2006/messages"><FolderShape/></GetFolder></soap:Body></soap:Envelope>"#.to_string();

        let resp = handle(State(state), headers, body).await;
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a backend outage must be retryable, not 401"
        );
        assert!(
            !resp
                .headers()
                .contains_key(axum::http::header::WWW_AUTHENTICATE),
            "a backend outage must not challenge for credentials"
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("12"),
            "a backend outage must advertise Retry-After so the client backs off"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("fault body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("ErrorServerBusy"),
            "the fault must be a retryable EWS code, got: {text}"
        );
        assert!(
            text.contains("<faultcode>s:Server</faultcode>"),
            "a backend outage is server-side and must not be an s:Client fault, got: {text}"
        );
    }

    /// A wrong password still yields 401, distinct from a backend outage.
    #[tokio::test]
    async fn handle_wrong_password_is_401() {
        // Point the JMAP backend at a stub that rejects with 401.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/session",
            axum::routing::get(|| async { (StatusCode::UNAUTHORIZED, "nope").into_response() }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut cfg = crate::config::Config {
            jmap_base: format!("http://127.0.0.1:{port}"),
            caldav_base: String::new(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        cfg.auth_cache_negative_ttl_secs = 0;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

        let mut headers = HeaderMap::new();
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode("user@example.com:pw");
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
        );
        headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https"),
        );
        let body = r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><GetFolder xmlns="http://schemas.microsoft.com/exchange/services/2006/messages"><FolderShape/></GetFolder></soap:Body></soap:Envelope>"#.to_string();
        let resp = handle(State(state), headers, body).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// §13: EWS ResolveNames must NOT expand distribution lists. A DL address
    /// resolves as-is if it matches a contact; its members are never inlined.
    #[tokio::test]
    async fn resolve_names_does_not_expand_distribution_lists() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            caldav_base: String::new(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let mut state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
        // Wire a NullDirectory so the directory lookup returns no matches at
        // all — any DL expansion would inject extra Resolution entries that
        // the test can detect.
        Arc::get_mut(&mut state).unwrap().directory =
            Some(Arc::new(crate::directory::NullDirectory)
                as Arc<dyn crate::directory::DirectoryLookup>);

        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        // Query for a DL address — call handle_resolve_names directly (not via
        // `handle`) so auth verification does not block the test.
        let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:ResolveNames xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                    xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:UnresolvedEntry>dl@example.com</m:UnresolvedEntry>
      <m:SearchScope>ActiveDirectory</m:SearchScope>
    </m:ResolveNames>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let resp = handle_resolve_names(&state, &auth, &body).await;
        let text = response_body(resp).await;
        // The resolution set must be empty (no matches, no DL expansion).
        assert!(
            text.contains("<m:ResolutionSet TotalItemsInView=\"0\""),
            "ResolveNames must not expand DLs, got: {text}"
        );
        assert!(
            !text.contains("dl-member"),
            "No DL member entries may appear, got: {text}"
        );
    }

    /// §13: EWS ResolveNames returns only matching contacts, never DL members.
    #[tokio::test]
    async fn resolve_names_returns_contacts_only_no_dl_expansion() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            caldav_base: String::new(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let mut state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

        // A directory whose search returns one contact whose address happens
        // to also be a DL address — ResolveNames must return only that contact,
        // never expand its (nonexistent) members.
        struct OneContactDir;
        impl crate::directory::DirectoryLookup for OneContactDir {
            fn search_blocking(
                &self,
                _query: &str,
                _limit: Option<usize>,
            ) -> Result<crate::directory::SearchResult, crate::directory::DirectoryError>
            {
                Ok(crate::directory::SearchResult {
                    contacts: vec![crate::directory::Contact {
                        display_name: "DL List".to_string(),
                        email: "dl@example.com".to_string(),
                        title: None,
                        office: None,
                        phone: None,
                        department: None,
                        company: None,
                        last_modified: None,
                    }],
                    distribution_lists: Vec::new(),
                    is_truncated: false,
                    total_estimate: 1,
                })
            }
            fn resolve_email_blocking(
                &self,
                _email: &str,
            ) -> Result<Option<crate::directory::Contact>, crate::directory::DirectoryError>
            {
                Ok(None)
            }
            fn expand_dl_blocking(
                &self,
                _email: &str,
            ) -> Result<Vec<crate::directory::Contact>, crate::directory::DirectoryError>
            {
                // This MUST NOT be called by ResolveNames. If it is, the test
                // will still pass on content (we assert no extra entries), but
                // the directory is set up to return members so we can detect
                // the failure.
                Ok(vec![crate::directory::Contact {
                    display_name: "Member One".to_string(),
                    email: "member-one@example.com".to_string(),
                    title: None,
                    office: None,
                    phone: None,
                    department: None,
                    company: None,
                    last_modified: None,
                }])
            }
            fn is_available(&self) -> bool {
                true
            }
        }
        Arc::get_mut(&mut state).unwrap().directory =
            Some(Arc::new(OneContactDir) as Arc<dyn crate::directory::DirectoryLookup>);

        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:ResolveNames xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                    xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:UnresolvedEntry>dl@example.com</m:UnresolvedEntry>
      <m:SearchScope>ActiveDirectory</m:SearchScope>
    </m:ResolveNames>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let resp = handle_resolve_names(&state, &auth, &body).await;
        let text = response_body(resp).await;
        // Exactly one Resolution (the contact itself), no DL member expansion.
        assert!(
            text.contains("<m:ResolutionSet TotalItemsInView=\"1\""),
            "ResolveNames must return exactly one contact, got: {text}"
        );
        assert!(
            text.contains("dl@example.com"),
            "The DL address itself must appear as a mailbox, got: {text}"
        );
        assert!(
            !text.contains("member-one@example.com"),
            "DL members must not be expanded into Resolutions, got: {text}"
        );
    }

    /// §13: EWS ResolveNames returns a distribution list itself as a single,
    /// non-expanding resolution when no contact matches. `ExpandDL` is the
    /// separate operation for retrieving members.
    #[tokio::test]
    async fn resolve_names_returns_distribution_list_as_single_resolution() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            caldav_base: String::new(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let mut state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

        // A directory whose search returns NO contacts but whose
        // `resolve_distribution_list_blocking` returns the DL itself —
        // ResolveNames must return exactly one Resolution for the DL with
        // `MailboxType=DistributionList` and no member expansion.
        struct DlOnlyDir;
        impl crate::directory::DirectoryLookup for DlOnlyDir {
            fn search_blocking(
                &self,
                _query: &str,
                _limit: Option<usize>,
            ) -> Result<crate::directory::SearchResult, crate::directory::DirectoryError>
            {
                Ok(crate::directory::SearchResult {
                    contacts: Vec::new(),
                    distribution_lists: Vec::new(),
                    is_truncated: false,
                    total_estimate: 0,
                })
            }
            fn resolve_email_blocking(
                &self,
                _email: &str,
            ) -> Result<Option<crate::directory::Contact>, crate::directory::DirectoryError>
            {
                Ok(None)
            }
            fn resolve_distribution_list_blocking(
                &self,
                email: &str,
            ) -> Result<Option<crate::directory::Contact>, crate::directory::DirectoryError>
            {
                if email == "dl@example.com" {
                    Ok(Some(crate::directory::Contact {
                        display_name: "DL List".to_string(),
                        email: "dl@example.com".to_string(),
                        title: None,
                        office: None,
                        phone: None,
                        department: None,
                        company: None,
                        last_modified: None,
                    }))
                } else {
                    Ok(None)
                }
            }
            fn expand_dl_blocking(
                &self,
                _email: &str,
            ) -> Result<Vec<crate::directory::Contact>, crate::directory::DirectoryError>
            {
                // This MUST NOT be called by ResolveNames. If it were, members
                // would be injected as extra Resolutions.
                Ok(vec![crate::directory::Contact {
                    display_name: "Member One".to_string(),
                    email: "member-one@example.com".to_string(),
                    title: None,
                    office: None,
                    phone: None,
                    department: None,
                    company: None,
                    last_modified: None,
                }])
            }
            fn is_available(&self) -> bool {
                true
            }
        }
        Arc::get_mut(&mut state).unwrap().directory =
            Some(Arc::new(DlOnlyDir) as Arc<dyn crate::directory::DirectoryLookup>);

        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:ResolveNames xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                    xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:UnresolvedEntry>dl@example.com</m:UnresolvedEntry>
      <m:SearchScope>ActiveDirectory</m:SearchScope>
    </m:ResolveNames>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let resp = handle_resolve_names(&state, &auth, &body).await;
        let text = response_body(resp).await;
        // Exactly one Resolution — the DL itself.
        assert!(
            text.contains("<m:ResolutionSet TotalItemsInView=\"1\""),
            "ResolveNames must return exactly one DL resolution, got: {text}"
        );
        assert!(
            text.contains("dl@example.com"),
            "The DL address must appear as a mailbox, got: {text}"
        );
        assert!(
            text.contains("<t:MailboxType>DistributionList</t:MailboxType>"),
            "The DL must be typed DistributionList, got: {text}"
        );
        assert!(
            !text.contains("member-one@example.com"),
            "DL members must not be expanded into Resolutions, got: {text}"
        );
    }

    // ---- AUDIT3.MD #3: EWS contact surface over JMAP Contacts ---------------

    /// Drive `handle_find_item` for the Contacts folder against the JMAP
    /// Contacts stub, then feed the returned ItemId into `handle_get_item`.
    #[tokio::test]
    async fn find_and_get_contacts_via_jmap() {
        let (base, _store) =
            crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
                crate::contacts::contact_test_support::seed_card(),
            ])
            .await;
        let state = crate::contacts::contact_test_support::state_for(&base).await;
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };

        let find_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:FindItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ParentFolderIds>
        <t:DistinguishedFolderId Id="contacts"/>
      </m:ParentFolderIds>
    </m:FindItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let find_text = response_body(handle_find_item(&state, &auth, &find_body).await).await;
        assert!(
            find_text.contains("<t:DisplayName>Jane Doe</t:DisplayName>"),
            "FindItem must surface the JMAP contact, got: {find_text}"
        );
        let item_id = find_text
            .split("<t:ItemId Id=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("FindItem returned a contact ItemId")
            .to_string();
        assert!(
            item_id.starts_with("contact-"),
            "contact ItemId must carry the contact- prefix, got {item_id}"
        );

        // The contact must now resolve through the GetItem dispatch — a contact
        // id is absent from the calendar map, so a misordered handler would
        // misroute this to JMAP email and fail.
        let get_body = format!(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#
        );
        let get_text = response_body(handle_get_item(&state, &auth, &get_body).await).await;
        assert!(
            get_text.contains("<t:Contact>") && get_text.contains("Jane Doe"),
            "GetItem must return the contact, got: {get_text}"
        );
        assert!(
            get_text.contains("jane@example.com"),
            "GetItem must return the contact email, got: {get_text}"
        );
    }

    /// A full contact lifecycle through the real EWS dispatch handlers:
    /// CreateItem → GetItem → UpdateItem → DeleteItem.
    #[tokio::test]
    async fn contact_lifecycle_via_jmap_ews_handlers() {
        let (base, _store) =
            crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
        let state = crate::contacts::contact_test_support::state_for(&base).await;
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };

        let create_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:SavedItemFolderId><t:DistinguishedFolderId Id="contacts"/></m:SavedItemFolderId>
      <m:Items>
        <t:Contact>
          <t:DisplayName>John Smith</t:DisplayName>
          <t:EmailAddresses><t:Entry Key="EmailAddress1">john@example.com</t:Entry></t:EmailAddresses>
        </t:Contact>
      </m:Items>
    </m:CreateItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let create_text =
            response_body(handle_create_item(&state, &auth, &create_body).await).await;
        let item_id = create_text
            .split("<t:ItemId Id=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or_else(|| panic!("CreateItem returned no ItemId, got: {create_text}"))
            .to_string();
        assert!(
            item_id.starts_with("contact-"),
            "created contact must get a contact- ServerId, got {item_id}"
        );

        // The row must be mapped to a JMAP href so subsequent ops target JMAP.
        let row = state
            .storage
            .get_contact("user@example.com", &item_id)
            .await
            .expect("db")
            .expect("contact row");
        assert!(
            row.carddav_href.starts_with("jmap://contacts/"),
            "contact must be mapped to the JMAP backend, got {}",
            row.carddav_href
        );

        // Update via the real dispatch: a changed DisplayName must round-trip.
        let update_body = format!(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemChanges>
        <t:ItemChange>
          <t:ItemId Id="{item_id}"/>
          <t:Updates>
            <t:SetItemField>
              <t:Contact><t:DisplayName>Johnny Smith</t:DisplayName></t:Contact>
            </t:SetItemField>
          </t:Updates>
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#
        );
        let update_text =
            response_body(handle_update_item(&state, &auth, &update_body).await).await;
        assert!(
            !update_text.contains("ResponseClass=\"Error\""),
            "UpdateItem must succeed, got: {update_text}"
        );

        let get_body = format!(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#
        );
        let get_text = response_body(handle_get_item(&state, &auth, &get_body).await).await;
        assert!(
            get_text.contains("Johnny Smith"),
            "UpdateItem change must be readable, got: {get_text}"
        );

        // Delete via the real dispatch.
        let delete_body = format!(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:DeleteItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:DeleteItem>
  </soap:Body>
</soap:Envelope>"#
        );
        let delete_text =
            response_body(handle_delete_item(&state, &auth, &delete_body).await).await;
        assert!(
            !delete_text.contains("ResponseClass=\"Error\""),
            "DeleteItem must succeed, got: {delete_text}"
        );
        assert!(
            state
                .storage
                .get_contact("user@example.com", &item_id)
                .await
                .expect("db")
                .is_none(),
            "the contact mapping row must be removed"
        );
    }

    /// A CreateItem response's ChangeKey must equal the ChangeKey FindItem and
    /// GetItem report for the same unchanged contact, and the created ServerId
    /// must survive re-listing (href-derived, not a create-time uuid).
    #[tokio::test]
    async fn create_contact_change_key_matches_read_paths() {
        let (base, _store) =
            crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
        let state = crate::contacts::contact_test_support::state_for(&base).await;
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };

        let create_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:SavedItemFolderId><t:DistinguishedFolderId Id="contacts"/></m:SavedItemFolderId>
      <m:Items>
        <t:Contact>
          <t:DisplayName>Pat Doe</t:DisplayName>
          <t:EmailAddresses><t:Entry Key="EmailAddress1">pat@example.com</t:Entry></t:EmailAddresses>
        </t:Contact>
      </m:Items>
    </m:CreateItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let create_text =
            response_body(handle_create_item(&state, &auth, &create_body).await).await;
        let item_id = create_text
            .split("<t:ItemId Id=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("CreateItem ItemId")
            .to_string();
        let create_key = create_text
            .split("ChangeKey=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("CreateItem ChangeKey")
            .to_string();

        // FindItem over the same folder must report the same id + change key.
        let find_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:FindItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ParentFolderIds>
        <t:DistinguishedFolderId Id="contacts"/>
      </m:ParentFolderIds>
    </m:FindItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let find_text = response_body(handle_find_item(&state, &auth, &find_body).await).await;
        assert!(
            find_text.contains(&format!("<t:ItemId Id=\"{item_id}\"")),
            "FindItem must re-list the created id {item_id}, got: {find_text}"
        );
        let find_key = find_text
            .split("<t:ItemId Id=\"")
            .nth(1)
            .and_then(|s| s.split("ChangeKey=\"").nth(1))
            .and_then(|s| s.split('"').next())
            .expect("FindItem ChangeKey")
            .to_string();
        assert_eq!(
            create_key, find_key,
            "CreateItem ChangeKey must match FindItem for an unchanged contact"
        );

        // GetItem must agree too.
        let get_body = format!(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#
        );
        let get_text = response_body(handle_get_item(&state, &auth, &get_body).await).await;
        let get_key = get_text
            .split("ChangeKey=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("GetItem ChangeKey")
            .to_string();
        assert_eq!(
            create_key, get_key,
            "CreateItem ChangeKey must match GetItem for an unchanged contact"
        );
    }

    /// When JMAP Contacts is preferred and advertised but unreachable, the
    /// contacts read paths must fail retryably rather than fall back to
    /// CardDAV (which would change the client-visible contact identity).
    #[tokio::test]
    async fn contacts_find_item_fails_retryably_on_jmap_outage() {
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            prefer_jmap_contacts: true,
            ..Default::default()
        };
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("storage");
        storage.init_schema().await.expect("schema");
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };

        let find_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:FindItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ParentFolderIds>
        <t:DistinguishedFolderId Id="contacts"/>
      </m:ParentFolderIds>
    </m:FindItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let find_text = response_body(handle_find_item(&state, &auth, &find_body).await).await;
        assert!(
            find_text.contains("ErrorServerBusy"),
            "a JMAP outage must be a retryable error, got: {find_text}"
        );
    }

    // ---- AUDIT3.MD #3: EWS contacts SyncFolderItems -------------------------

    fn sync_contacts_request(sync_state: Option<&str>) -> String {
        let state_xml = match sync_state {
            Some(s) => format!("<m:SyncState>{s}</m:SyncState>"),
            None => String::new(),
        };
        format!(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:SyncFolderItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                       xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:SyncFolderId><t:DistinguishedFolderId Id="contacts"/></m:SyncFolderId>
      {state_xml}
      <m:MaxChangesReturned>512</m:MaxChangesReturned>
    </m:SyncFolderItems>
  </soap:Body>
</soap:Envelope>"#
        )
    }

    fn extract_contact_sync_state(text: &str) -> String {
        text.split("<m:SyncState>")
            .nth(1)
            .and_then(|s| s.split("</m:SyncState>").next())
            .expect("SyncState present")
            .to_string()
    }

    /// The Contacts folder must be served by the contact backend, not fall
    /// through to the calendar path, and a re-sync of an unchanged set must
    /// report no changes.
    #[tokio::test]
    async fn sync_contacts_folder_primes_then_reports_delta() {
        let (base, store) =
            crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
                crate::contacts::contact_test_support::seed_card(),
            ])
            .await;
        let state = crate::contacts::contact_test_support::state_for(&base).await;
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };

        // Prime: one contact, delivered as Create.
        let prime = response_body(
            handle_sync_folder_items(&state, &auth, &sync_contacts_request(None)).await,
        )
        .await;
        assert!(
            prime.contains("<t:Create>") && prime.contains("Jane Doe"),
            "prime must Create the contact, got: {prime}"
        );
        assert!(
            !prime.contains("<t:CalendarItem>") && !prime.contains("<t:Update>"),
            "a contacts sync must not emit calendar items, got: {prime}"
        );
        assert!(prime.contains("<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"));
        let state_token = extract_contact_sync_state(&prime);

        // Re-sync the unchanged set: no changes.
        let resync = response_body(
            handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token)))
                .await,
        )
        .await;
        assert!(
            !resync.contains("<t:Create>")
                && !resync.contains("<t:Update>")
                && !resync.contains("<t:Delete>"),
            "an unchanged contact set must yield no changes, got: {resync}"
        );
        assert!(resync.contains("<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"));

        // Add a second contact: only the new one is delivered.
        store.lock().unwrap().insert(
            "c2".to_string(),
            serde_json::json!({
                "id": "c2",
                "uid": "uid-2",
                "name": { "@type": "Name", "full": "John Smith" },
                "emails": { "e1": { "address": "john@example.com" } }
            }),
        );
        let delta = response_body(
            handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token)))
                .await,
        )
        .await;
        assert!(
            delta.contains("<t:Create>") && delta.contains("John Smith"),
            "the added contact must be Created, got: {delta}"
        );
        assert!(
            !delta.contains("Jane Doe"),
            "an unchanged contact must not be re-sent, got: {delta}"
        );
        let state_token = extract_contact_sync_state(&delta);

        // Remove the first contact: it is delivered as Delete.
        store.lock().unwrap().remove("c1");
        let deleted = response_body(
            handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token)))
                .await,
        )
        .await;
        assert!(
            deleted.contains("<t:Delete>") && !deleted.contains("Jane Doe"),
            "the removed contact must be Deleted, got: {deleted}"
        );
        assert!(
            !deleted.contains("John Smith"),
            "the unchanged contact must not be re-sent, got: {deleted}"
        );
    }

    /// A contact edit changes its ChangeKey, so a re-sync delivers an Update
    /// for the changed contact only.
    #[tokio::test]
    async fn sync_contacts_folder_detects_edit() {
        let (base, store) =
            crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
                crate::contacts::contact_test_support::seed_card(),
            ])
            .await;
        let state = crate::contacts::contact_test_support::state_for(&base).await;
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };

        let prime = response_body(
            handle_sync_folder_items(&state, &auth, &sync_contacts_request(None)).await,
        )
        .await;
        let state_token = extract_contact_sync_state(&prime);

        // Edit the contact's full name in the backend store.
        {
            let mut guard = store.lock().unwrap();
            let card = guard.get_mut("c1").unwrap();
            card["name"] = serde_json::json!({ "@type": "Name", "full": "Jane R. Doe" });
        }
        let delta = response_body(
            handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token)))
                .await,
        )
        .await;
        assert!(
            delta.contains("<t:Update>") && delta.contains("Jane R. Doe"),
            "the edited contact must be Updated, got: {delta}"
        );
    }

    /// The contacts SyncState round-trips through encode/decode and a foreign
    /// cursor is treated as a fresh prime rather than an error.
    #[test]
    fn contact_sync_state_roundtrips_and_rejects_foreign() {
        let entries = vec![
            ("contact-a".to_string(), "ck-1".to_string()),
            ("contact-b".to_string(), "ck-2".to_string()),
        ];
        let encoded = encode_contact_sync_state(&entries);
        let decoded = decode_contact_sync_state(&encoded).expect("decodes");
        assert_eq!(decoded.len(), 2);
        assert!(decoded.contains(&("contact-a".to_string(), "ck-1".to_string())));
        assert!(decoded.contains(&("contact-b".to_string(), "ck-2".to_string())));

        // A calendar/email cursor or garbage is not a contact cursor.
        assert!(decode_contact_sync_state("not-base64!!!").is_none());
        let calendar = encode_sync_state_cursor(5, 5);
        assert!(decode_contact_sync_state(&calendar).is_none());
    }

    /// A contact delete must not be misrouted to JMAP email: the delete
    /// dispatch computes `is_email` from a missing calendar row, so the contact
    /// check has to run first.
    #[tokio::test]
    async fn contact_delete_is_not_misrouted_to_email() {
        let (base, _store) =
            crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
        let state = crate::contacts::contact_test_support::state_for(&base).await;
        state
            .storage
            .upsert_contact(
                "user@example.com",
                "jmap://contacts/c9",
                "contact-deadbeef",
                Some("e"),
                Some("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Zed\r\nEND:VCARD\r\n"),
            )
            .await
            .expect("seed contact");

        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let delete_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:DeleteItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemIds><t:ItemId Id="contact-deadbeef"/></m:ItemIds>
    </m:DeleteItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
        let text = response_body(handle_delete_item(&state, &auth, &delete_body).await).await;
        assert!(
            !text.contains("ErrorItemNotFound") && !text.contains("ResponseClass=\"Error\""),
            "a contact delete must be handled by the contact path, got: {text}"
        );
        assert!(
            state
                .storage
                .get_contact("user@example.com", "contact-deadbeef")
                .await
                .expect("db")
                .is_none()
        );
    }

    /// A transient `Email/get` failure while rendering an EWS email delta
    /// `Create` must FAIL CLOSED: storing the advanced `SyncState` would make
    /// `Email/queryChanges` never offer the id again, so the message would be
    /// lost forever. A genuinely vanished id (`Ok(None)`) is still skipped.
    #[tokio::test]
    async fn sync_email_folder_items_fails_closed_on_transient_get_error() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let calls = req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let has_get = calls
                .iter()
                .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/get"));
            if has_get {
                // Transient backend failure fetching the changed message.
                return axum::response::Response::builder()
                    .status(500)
                    .body(axum::body::Body::from("backend down"))
                    .unwrap();
            }
            let mut responses = Vec::new();
            for call in calls {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId":"a",
                        "oldQueryState":"S0",
                        "newQueryState":"S1",
                        "added":[{"id":"m2","index":0}],
                        "removed":[],
                    }),
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        // A persisted delta state: the request is a follow-up, not a prime.
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;
        assert!(
            text.contains("ErrorInternalServerError"),
            "a transient Email/get failure must fail the delta closed: {text}"
        );
        assert_eq!(
            state
                .storage
                .get_ews_sync_state(owner, &folder_id)
                .await
                .unwrap()
                .as_deref(),
            Some("S0"),
            "the stored SyncState must be untouched so the id is re-offered"
        );
    }

    /// A fresh EWS email prime must SEED the flag baseline for every message it
    /// delivers as a `<t:Create>`: a message that arrived during pagination is
    /// absent from the baseline captured at the start of the prime, and the
    /// bounded rotating scan records a first observation WITHOUT a change, so a
    /// flag edit made before the scan reaches the message would be silently
    /// dropped. The delivered keywords must therefore be recorded.
    #[tokio::test]
    async fn sync_email_folder_items_prime_seeds_keyword_baseline() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(body: String) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                    }
                    "Email/get" => {
                        // The baseline CAPTURE requests only `["keywords"]` and
                        // sees a STALE flag set; the prime's delivery fetch
                        // requests the full property set and sees the CURRENT
                        // set. Only the delivered-message seed can make the
                        // final baseline match the current set.
                        let only_keywords = args
                            .get("properties")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len() == 1 && a[0].as_str() == Some("keywords"))
                            .unwrap_or(false);
                        if only_keywords {
                            json!({"accountId":"a","state":"D0","list":[
                                {"id":"m1","keywords":{"$seen":true}}
                            ]})
                        } else {
                            json!({"accountId":"a","state":"D0","list":[
                                {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{"$seen":true,"$flagged":true},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
                            ]})
                        }
                    }
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);

        // A fresh prime: no SyncState element.
        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;
        assert!(
            text.contains("<t:Create>"),
            "the prime must deliver the message as a Create: {text}"
        );

        let seeded = state
            .storage
            .get_email_keyword(owner, &folder_id, "m1")
            .await
            .unwrap();
        let mut expected = vec!["$flagged".to_string(), "$seen".to_string()];
        expected.sort();
        assert_eq!(
            seeded,
            Some(expected),
            "the delivered Create's keywords must be seeded into the flag baseline"
        );
    }

    /// A message that leaves the mailbox between `Email/query` and `Email/get`
    /// is a GHOST: it sits inside the prime's query state, so no later delta
    /// ever reports its departure and the client would keep an item it cannot
    /// open or change. The prime delivers only messages the mailbox still
    /// holds.
    #[tokio::test]
    async fn sync_email_folder_items_prime_skips_message_that_left_the_mailbox() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(body: String) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => json!({
                        "accountId":"a","queryState":"QS0","ids":["m1","m2"],"total":2,"position":0
                    }),
                    "Email/get" => {
                        // The capture only asks for keywords (no membership);
                        // the delivery fetch reports current membership, where
                        // `m2` has already moved to another mailbox.
                        let only_keywords = args
                            .get("properties")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len() == 1 && a[0].as_str() == Some("keywords"))
                            .unwrap_or(false);
                        if only_keywords {
                            json!({"accountId":"a","state":"D0","list":[
                                {"id":"m1","keywords":{}},
                                {"id":"m2","keywords":{}}
                            ]})
                        } else {
                            json!({"accountId":"a","state":"D0","list":[
                                {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"kept","receivedAt":"2026-01-01T00:00:00Z"},
                                {"id":"m2","mailboxIds":{"mbx-other":true},"keywords":{},"subject":"ghost","receivedAt":"2026-01-02T00:00:00Z"}
                            ]})
                        }
                    }
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert!(
            text.contains("kept") && !text.contains("ghost"),
            "only messages still in the mailbox may be delivered: {text}"
        );
        // The ghost must not enter the delivered-membership ledger either, or a
        // later re-arrival of the same id would be classified as a held Update.
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        assert!(
            !state
                .storage
                .has_email_delivered_membership(owner, &folder_id, "m2")
                .await
                .unwrap(),
            "a skipped ghost must not be recorded as delivered"
        );
    }

    /// An EWS email delta must surface a flag (`keywords`) change that
    /// `Email/queryChanges` cannot report — it tracks only query-set membership
    /// — by diffing the live mailbox against the stored keyword baseline, the
    /// same recovery the EAS `Sync` delta uses. Without this, a flag edit made
    /// by another client on the same mailbox would never reach an EWS client.
    #[tokio::test]
    async fn sync_email_folder_items_reports_keyword_change_from_baseline() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let email = json!({
                    "id": "m1",
                    "blobId": "b1",
                    "threadId": "t1",
                    "mailboxIds": {"mbx-inbox": true},
                    "keywords": {"$seen": true},
                    "subject": "hello",
                    "from": [{"name": "S", "email": "s@example.com"}],
                    "to": [{"name": "R", "email": "r@example.com"}],
                    "receivedAt": "2026-11-10T12:00:00Z",
                    "sentAt": "2026-11-10T12:00:00Z",
                    "size": 10,
                    "preview": "hi",
                    "hasAttachment": false
                });
                let result = match name {
                    // The membership feed is QUIET: the flag edit did not
                    // change the query set.
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ["m1"],
                        "total": 1,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [email],
                    }),
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");
        // Baseline: m1 was UNREAD. The live mailbox now reports `$seen`, so the
        // delta must emit an Update even though the query feed is silent.
        state
            .storage
            .upsert_email_keyword(owner, &folder_id, "m1", &[])
            .await
            .expect("seed baseline");

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;
        assert!(
            text.contains("<t:Update>"),
            "a flag change invisible to Email/queryChanges must render an Update: {text}"
        );
        assert!(
            !text.contains("<t:Create>"),
            "the message did not enter the mailbox, so it must not be a Create: {text}"
        );
        // The baseline advanced to the observed keywords.
        let baseline = state
            .storage
            .get_email_keyword(owner, &folder_id, "m1")
            .await
            .unwrap()
            .expect("baseline persisted after a delivered change");
        assert!(
            baseline.contains(&"$seen".to_string()),
            "baseline must record the new keyword set: {baseline:?}"
        );
        assert_eq!(
            state
                .storage
                .get_ews_sync_state(owner, &folder_id)
                .await
                .unwrap()
                .as_deref(),
            Some("S1"),
            "the delivered delta must advance the stored SyncState"
        );
    }

    /// Spawn a JMAP stub for the EWS email delta with a QUIET membership feed
    /// (`Email/queryChanges` reports no added/removed) but `count` messages whose
    /// live `$seen` keyword differs from an empty baseline. The caller seeds the
    /// baselines.
    async fn spawn_flag_delta_stub(count: usize) -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            count: usize,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            let ids: Vec<String> = (0..ctl.count).map(|i| format!("m{i}")).collect();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ids,
                        "total": ids.len(),
                        "position": 0,
                    }),
                    "Email/get" => {
                        let list: Vec<Value> = ids
                            .iter()
                            .map(|id| {
                                json!({
                                    "id": id,
                                    "blobId": "b1",
                                    "threadId": "t1",
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": {"$seen": true},
                                    "subject": "hello",
                                    "from": [{"name": "S", "email": "s@example.com"}],
                                    "to": [{"name": "R", "email": "r@example.com"}],
                                    "receivedAt": "2026-11-10T12:00:00Z",
                                    "sentAt": "2026-11-10T12:00:00Z",
                                    "size": 10,
                                    "preview": "hi",
                                    "hasAttachment": false
                                })
                            })
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl {
            base: base.clone(),
            count,
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    async fn flag_delta_state(
        base: String,
        count: usize,
    ) -> (
        std::sync::Arc<crate::models::AppState>,
        &'static str,
        String,
    ) {
        use std::sync::Arc as StdArc;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");
        for i in 0..count {
            state
                .storage
                .upsert_email_keyword(owner, &folder_id, &format!("m{i}"), &[])
                .await
                .expect("seed baseline");
        }
        (state, owner, folder_id)
    }

    /// An id in BOTH `Email/queryChanges` `added` and `removed` is ambiguous.
    /// When the folder has NEVER delivered it (no flag baseline row), it is a
    /// NEW arrival (its `inMailbox` membership flipped), so it must be rendered
    /// as exactly one `<t:Create>` — never a `<t:Delete>` (which would tell the
    /// client to drop a message it just received) and never a silent skip.
    #[tokio::test]
    async fn sync_email_folder_items_overlap_new_arrival_is_created_not_deleted() {
        let base = spawn_overlap_delta_stub().await;
        let (state, owner, folder_id) = overlap_delta_state(base, /*held=*/ false).await;
        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            text.matches("<t:Create>").count(),
            1,
            "a new arrival present in both lists must be Created: {text}"
        );
        assert_eq!(
            text.matches("<t:Delete>").count(),
            0,
            "a new arrival must never be Deleted: {text}"
        );
        assert_eq!(
            text.matches("<t:Update>").count(),
            0,
            "a new arrival must not be rendered as an Update: {text}"
        );
        let _ = (owner, folder_id);
    }

    /// The held-in-folder case of the same overlap: the folder HAS delivered the
    /// id (a flag baseline row exists), so the membership flip is a re-sort of a
    /// message the client already holds — an in-place `<t:Update>`, never a
    /// `<t:Create>` (which would duplicate it) or a `<t:Delete>`.
    #[tokio::test]
    async fn sync_email_folder_items_overlap_held_reorder_is_updated() {
        let base = spawn_overlap_delta_stub().await;
        let (state, _owner, _folder_id) = overlap_delta_state(base, /*held=*/ true).await;
        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            text.matches("<t:Update>").count(),
            1,
            "a held reorder must be Updated in place: {text}"
        );
        assert_eq!(
            text.matches("<t:Create>").count(),
            0,
            "a held reorder must not be re-Created: {text}"
        );
        assert_eq!(
            text.matches("<t:Delete>").count(),
            0,
            "a held reorder must not be Deleted: {text}"
        );
    }

    /// A stub whose `Email/queryChanges` reports a single id `m1` as BOTH added
    /// and removed (the RFC 8620 §5.6 shape for a mutable-filter-property change)
    /// and whose `Email/get` serves `m1`.
    async fn spawn_overlap_delta_stub() -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m1", "index": 0}],
                        "removed": ["m1"],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ["m1"],
                        "total": 1,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [{
                            "id": "m1",
                            "blobId": "b1",
                            "threadId": "t1",
                            "mailboxIds": {"mbx-inbox": true},
                            "keywords": {"$seen": true},
                            "subject": "hello",
                            "from": [{"name": "S", "email": "s@example.com"}],
                            "to": [{"name": "R", "email": "r@example.com"}],
                            "receivedAt": "2026-11-10T12:00:00Z",
                            "sentAt": "2026-11-10T12:00:00Z",
                            "size": 10,
                            "preview": "hi",
                            "hasAttachment": false
                        }]
                    }),
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// A stub whose `Email/queryChanges` reports a single id `m1` as REMOVED only
    /// (a genuine departure from the mailbox) and whose `Email/query`/`Email/get`
    /// serve an empty mailbox (the scan sees nothing).
    async fn spawn_departure_delta_stub() -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": ["m1"],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": [],
                        "total": 0,
                        "position": 0,
                    }),
                    "Email/get" => json!({"accountId": "a", "state": "S1", "list": []}),
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// A departure delta (a pure `removed` id) must render `<t:Delete>` AND prune
    /// the departed id's delivered-membership row in the same commit as the new
    /// `SyncState` — a retained row would make a later re-arrival of that id look
    /// like an in-place `Update` instead of the `Create` it is.
    #[tokio::test]
    async fn sync_email_folder_items_departure_prunes_delivered_membership() {
        let base = spawn_departure_delta_stub().await;
        // The folder previously delivered `m1` (a recorded membership row).
        let (state, owner, folder_id) = overlap_delta_state(base, /*held=*/ true).await;
        assert!(
            state
                .storage
                .has_email_delivered_membership(owner, &folder_id, "m1")
                .await
                .unwrap(),
            "precondition: the folder delivered m1"
        );

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            text.matches("<t:Delete>").count(),
            1,
            "a departure must be rendered as a Delete: {text}"
        );
        assert!(
            !state
                .storage
                .has_email_delivered_membership(owner, &folder_id, "m1")
                .await
                .unwrap(),
            "a delivered Delete must prune the departed id's membership row: {text}"
        );
    }

    /// A FRESH prime (null SyncState) clears the folder's delivered-membership
    /// ledger before re-recording its delivered set: a stale row from a prior
    /// stream for an id no longer in the mailbox must not survive to make a later
    /// re-arrival of that id look like an in-place `Update`.
    #[tokio::test]
    async fn sync_email_prime_clears_stale_delivered_membership() {
        let base = spawn_paged_email_stub(vec!["m0"]).await;
        let (state, owner, folder_id) = paged_email_state(base).await;
        // A stale row from a prior stream for an id the prime will NOT deliver.
        state
            .storage
            .record_email_delivered_membership(owner, &folder_id, "stale")
            .await
            .unwrap();

        let text = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 10)).await,
        )
        .await;
        assert!(
            text.contains("m0"),
            "the prime must deliver the live message: {text}"
        );
        assert!(
            !state
                .storage
                .has_email_delivered_membership(owner, &folder_id, "stale")
                .await
                .unwrap(),
            "a fresh prime must clear the stale delivered-membership row"
        );
        assert!(
            state
                .storage
                .has_email_delivered_membership(owner, &folder_id, "m0")
                .await
                .unwrap(),
            "the prime must record its own delivered message"
        );
    }

    /// State for the overlap tests: a persisted `S0` delta state and, when
    /// `held`, a flag baseline row for `m1` (the folder already delivered it).
    async fn overlap_delta_state(
        base: String,
        held: bool,
    ) -> (
        std::sync::Arc<crate::models::AppState>,
        &'static str,
        String,
    ) {
        use std::sync::Arc as StdArc;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");
        if held {
            // "Held" is DELIVERED membership (the client received a Create for
            // this id), NOT a keyword-baseline row: the baseline is written for
            // merely-observed messages too, so it is not proof of delivery.
            state
                .storage
                .record_email_delivered_membership(owner, &folder_id, "m1")
                .await
                .expect("seed delivered membership");
        }
        (state, owner, folder_id)
    }

    /// A retry that echoes the SAME incoming `SyncState` must replay the exact
    /// response: the flag-scan baseline advanced when the first response was
    /// built, so recomputing would find the feed quiet and the scan clean and
    /// emit an empty delta — silently dropping the flag `<t:Update>` the client
    /// never received (the HTTP response was lost). The replay cache makes the
    /// retry deliver the identical `<Changes>`.
    #[tokio::test]
    async fn sync_email_folder_items_replays_cached_response_for_same_cursor() {
        let base = spawn_flag_delta_stub(1).await;
        let (state, owner, folder_id) = flag_delta_state(base, 1).await;
        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;

        let first =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            first.matches("<t:Update>").count(),
            1,
            "the first delta must report the flag change: {first}"
        );

        // The retry echoes S0 again (the client never advanced). The baseline has
        // moved, so a recompute would be empty; the cache must replay the Update.
        let second =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            second.matches("<t:Update>").count(),
            1,
            "a retry from the same cursor must replay the flag Update: {second}"
        );
        // The replay is byte-identical, so the retry carries the SAME wrapped
        // outgoing token the first response did, and that token decodes to the
        // backend query state S1.
        let first_state = extract_email_sync_state(&first);
        let second_state = extract_email_sync_state(&second);
        assert_eq!(
            first_state, second_state,
            "the replay must carry the same outgoing SyncState: {second}"
        );
        assert_eq!(
            decode_delta_sync_state(&first_state).map(|(base, _)| base),
            Some("S1".to_string()),
            "the outgoing token must wrap the backend query state S1: {first_state}"
        );

        // A client that has MOVED ON (a different cursor) must not see a stale
        // replay: the cache is keyed on the incoming cursor.
        assert!(
            state
                .storage
                .get_ews_delta_replay(owner, &folder_id, "S1")
                .await
                .unwrap()
                .is_none(),
            "the replay cache must not match a cursor the client never sent"
        );
    }

    /// Two CONCURRENT deltas carrying the SAME incoming cursor must not race the
    /// replay cache: without the per-(owner, folder) lock, both could miss the
    /// cache, run the keyword scan, and the second's replay write could replace
    /// the first's — dropping the flag `<t:Update>` if the first response was
    /// lost. The lock serializes the lookup-through-write, so the loser replays
    /// the winner's cached response (both responses carry the Update).
    #[tokio::test]
    async fn sync_email_folder_items_serializes_concurrent_same_cursor_requests() {
        let base = spawn_flag_delta_stub(1).await;
        let (state, _owner, _folder_id) = flag_delta_state(base, 1).await;
        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;

        let first_state = state.clone();
        let second_state = state.clone();
        let (first, second) = tokio::join!(
            async move {
                response_body(handle_sync_folder_items(&first_state, &meeting_auth(), body).await)
                    .await
            },
            async move {
                response_body(handle_sync_folder_items(&second_state, &meeting_auth(), body).await)
                    .await
            },
        );

        // Exactly one response runs the scan and the other replays it; BOTH must
        // carry the flag Update — the loser must never produce an empty delta
        // that overwrites the winner's replay entry.
        assert_eq!(
            first.matches("<t:Update>").count(),
            1,
            "one of two concurrent same-cursor deltas must carry the flag Update: {first}"
        );
        assert_eq!(
            second.matches("<t:Update>").count(),
            1,
            "both concurrent same-cursor deltas must carry the flag Update: {second}"
        );
    }

    /// A QUIET delta (the backend reports no membership change, so its
    /// `newQueryState` equals the client's cursor) must NOT pin the client to
    /// the cached response: the outgoing `SyncState` is wrapped with a fresh
    /// nonce, so the client's next request carries a token that never matches
    /// the replay entry cached under its previous token, and the backend is
    /// consulted again. Regression for the unchanged-token replay bug: without
    /// the nonce, the first (empty) delta would be replayed forever and a later
    /// arrival would never be delivered.
    #[tokio::test]
    async fn sync_email_folder_items_unchanged_state_is_not_replayed_for_next_request() {
        let base = spawn_quiet_then_arrival_delta_stub().await;
        let (state, _owner, _folder_id) = quiet_then_arrival_state(base).await;

        // First delta: the feed is quiet, so it reports no changes and the
        // backend echoes the cursor S0 as `newQueryState`.
        let first = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_delta_request(Some("S0")))
                .await,
        )
        .await;
        assert_eq!(
            first.matches("<t:Create>").count(),
            0,
            "a quiet delta must report no Create: {first}"
        );
        let first_state = extract_email_sync_state(&first);
        assert_ne!(
            first_state, "S0",
            "the outgoing SyncState must differ from the incoming cursor: {first}"
        );

        // The client's NEXT request carries the token the quiet delta returned.
        // The backend now reports a new arrival; it MUST be delivered (the bug
        // replayed the empty cached response instead).
        let second = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_delta_request(Some(&first_state)),
            )
            .await,
        )
        .await;
        assert_eq!(
            second.matches("<t:Create>").count(),
            1,
            "a later arrival must be delivered after a quiet delta: {second}"
        );
    }

    /// A message the prime already delivered must NOT be re-sent as a Create
    /// when the first delta's `Email/queryChanges` lists it as added: the prime
    /// returns the query state captured BEFORE the message arrived, so an
    /// in-prime arrival is reported again by the first delta. The
    /// delivered-membership ledger proves the client already holds it.
    #[tokio::test]
    async fn sync_email_folder_items_delivered_prime_arrival_is_not_recreated() {
        let base = spawn_quiet_then_arrival_delta_stub().await;
        let (state, owner, folder_id) = quiet_then_arrival_state(base).await;
        // The prime delivered `m1` (a recorded membership row), so the first
        // delta must not send a second Create for it.
        state
            .storage
            .record_email_delivered_membership(owner, &folder_id, "m1")
            .await
            .unwrap();

        let first = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_delta_request(Some("S0")))
                .await,
        )
        .await;
        let first_state = extract_email_sync_state(&first);

        // The backend now reports `m1` in `added` only (not removed); it was
        // delivered by the prime, so this delta must NOT emit a Create.
        let second = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_delta_request(Some(&first_state)),
            )
            .await,
        )
        .await;
        assert_eq!(
            second.matches("<t:Create>").count(),
            0,
            "a prime-delivered arrival must not be re-created: {second}"
        );
    }

    /// The same nonce guarantee for a FLAG-only change: after a quiet delta, a
    /// later delta whose membership feed is still quiet but whose keyword scan
    /// observes a flag edit must deliver the `<t:Update>` (the bug replayed the
    /// empty cached response and swallowed it).
    #[tokio::test]
    async fn sync_email_folder_items_flag_change_after_quiet_delta_is_delivered() {
        let base = spawn_stateful_delta_stub(StatefulDeltaMode::QuietAlways).await;
        let (state, owner, folder_id) = quiet_then_arrival_state(base).await;
        // The client's last-known flags for m1 MATCH the stub's live flags
        // (`$seen`), so the first delta has no flag difference to report.
        state
            .storage
            .upsert_email_keyword(owner, &folder_id, "m1", &["$seen".to_string()])
            .await
            .expect("seed matching baseline");

        let first = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_delta_request(Some("S0")))
                .await,
        )
        .await;
        assert_eq!(
            first.matches("<t:Update>").count(),
            0,
            "the quiet delta must report no flag Update: {first}"
        );
        let first_state = extract_email_sync_state(&first);

        // Between syncs m1's flags changed relative to what the client last saw
        // (the baseline is reset to "unseen"), while the membership feed stays
        // quiet. The client's next request carries the quiet delta's token.
        state
            .storage
            .upsert_email_keyword(owner, &folder_id, "m1", &[])
            .await
            .expect("reset baseline to simulate a flag edit");

        let second = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_delta_request(Some(&first_state)),
            )
            .await,
        )
        .await;
        assert_eq!(
            second.matches("<t:Update>").count(),
            1,
            "a flag edit after a quiet delta must be delivered: {second}"
        );
    }

    /// A stateful stub whose FIRST `Email/queryChanges` is quiet (echoing the
    /// cursor) and whose SECOND reports `m1` as a new arrival. `Email/get`
    /// serves `m1` with `$seen`.
    async fn spawn_quiet_then_arrival_delta_stub() -> String {
        spawn_stateful_delta_stub(StatefulDeltaMode::QuietThenArrival).await
    }

    /// Which scripted `Email/queryChanges` behaviour [`spawn_stateful_delta_stub`]
    /// serves.
    #[derive(Clone, Copy)]
    enum StatefulDeltaMode {
        /// Quiet on the first call, a single new arrival on the second.
        QuietThenArrival,
        /// Quiet on every call.
        QuietAlways,
    }

    /// A stub whose `Email/queryChanges` follows [`StatefulDeltaMode`] and whose
    /// `Email/query`/`Email/get` serve the mailbox and its messages (so the
    /// keyword scan observes `m1`).
    async fn spawn_stateful_delta_stub(mode: StatefulDeltaMode) -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            mode: StatefulDeltaMode,
            query_calls: std::sync::Arc<AtomicUsize>,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            let email = json!({
                "id": "m1",
                "blobId": "b1",
                "threadId": "t1",
                "mailboxIds": {"mbx-inbox": true},
                "keywords": {"$seen": true},
                "subject": "hello",
                "from": [{"name": "S", "email": "s@example.com"}],
                "to": [{"name": "R", "email": "r@example.com"}],
                "receivedAt": "2026-11-10T12:00:00Z",
                "sentAt": "2026-11-10T12:00:00Z",
                "size": 10,
                "preview": "hi",
                "hasAttachment": false
            });
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => {
                        let call_no = ctl.query_calls.fetch_add(1, Ordering::SeqCst);
                        let arrival =
                            matches!(ctl.mode, StatefulDeltaMode::QuietThenArrival) && call_no >= 1;
                        if arrival {
                            json!({
                                "accountId": "a",
                                "oldQueryState": "S0",
                                "newQueryState": "S1",
                                "added": [{"id": "m1", "index": 0}],
                                "removed": [],
                            })
                        } else {
                            json!({
                                "accountId": "a",
                                "oldQueryState": "S0",
                                "newQueryState": "S0",
                                "added": [],
                                "removed": [],
                            })
                        }
                    }
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ["m1"],
                        "total": 1,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [email],
                    }),
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl {
            base: base.clone(),
            mode,
            query_calls: std::sync::Arc::new(AtomicUsize::new(0)),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// Build an in-memory state whose stored EWS email delta cursor is `S0`.
    async fn quiet_then_arrival_state(
        base: String,
    ) -> (
        std::sync::Arc<crate::models::AppState>,
        &'static str,
        String,
    ) {
        use std::sync::Arc as StdArc;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");
        (state, owner, folder_id)
    }

    /// An EWS email `SyncFolderItems` request body for the Inbox with an
    /// optional `SyncState`.
    fn email_delta_request(sync_state: Option<&str>) -> String {
        let state_xml = match sync_state {
            Some(s) => format!("<m:SyncState>{s}</m:SyncState>"),
            None => String::new(),
        };
        format!(
            r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId>{state_xml}<m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#
        )
    }

    /// `MaxChangesReturned` bounds the WHOLE `<Changes>` list, not just the
    /// membership feed. With a quiet `Email/queryChanges` and three changed flags,
    /// a `MaxChangesReturned` of 1 must deliver exactly one flag `<t:Update>` and
    /// report `IncludesLastItemInRange=false` (the rest are deferred and
    /// discoverable from the held scan position), while still advancing the stored
    /// SyncState because the membership set itself is complete.
    #[tokio::test]
    async fn sync_email_folder_items_defers_flag_changes_beyond_max_changes() {
        let base = spawn_flag_delta_stub(3).await;
        let (state, owner, folder_id) = flag_delta_state(base, 3).await;

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>1</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            text.matches("<t:Update>").count(),
            1,
            "the flag budget must cap the Updates at MaxChangesReturned: {text}"
        );
        assert!(
            text.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
            "a deferred flag change must mark the range incomplete: {text}"
        );
        // The membership set is complete, so the state advances; the deferred edits
        // stay discoverable from the held scan position (their baselines did NOT
        // advance).
        assert_eq!(
            state
                .storage
                .get_ews_sync_state(owner, &folder_id)
                .await
                .unwrap()
                .as_deref(),
            Some("S1"),
            "a complete membership set must advance the stored SyncState"
        );
        let advanced = state
            .storage
            .get_email_keyword(owner, &folder_id, "m0")
            .await
            .unwrap()
            .expect("baseline row");
        assert!(
            advanced.contains(&"$seen".to_string()),
            "the delivered id's baseline must advance: {advanced:?}"
        );
        for deferred in ["m1", "m2"] {
            let row = state
                .storage
                .get_email_keyword(owner, &folder_id, deferred)
                .await
                .unwrap()
                .expect("baseline row");
            assert!(
                row.is_empty(),
                "a deferred id's baseline must stay stale so its change re-emits: {deferred} = {row:?}"
            );
        }
    }

    /// The flag scan is bounded to `KEYWORD_SCAN_MAX_PAGES` pages per delta.
    /// When it stops at that PAGE CAP with entries still remaining — the change
    /// budget NOT spent — the range is still incomplete and the caller must
    /// report `IncludesLastItemInRange=false` so the client syncs again to drain
    /// the unvisited tail. This pins the page-cap exit specifically; a spent
    /// change budget is covered by the `defers_flag_changes_beyond_max_changes`
    /// test.
    #[tokio::test]
    async fn sync_email_folder_items_reports_page_cap_exit_as_incomplete() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        const PAGE: u64 = 500;

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(body: String) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            let mut page_ids: Vec<String> = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    "Email/query" => {
                        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                        page_ids = (0..PAGE).map(|i| format!("m{}", position + i)).collect();
                        json!({
                            "accountId": "a",
                            "queryState": "S1",
                            "ids": page_ids,
                            "total": 100_000,
                            "position": position,
                        })
                    }
                    "Email/get" => {
                        // The SCAN issues `Email/get` with a `#ids` back-reference
                        // to its preceding `Email/query`; the flag-op RENDER issues
                        // `Email/get` with an explicit `ids` list. Honour both, or
                        // the render would fetch an empty list and skip the op.
                        let want: Vec<String> =
                            if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
                                arr.iter()
                                    .filter_map(|v| v.as_str())
                                    .map(String::from)
                                    .collect()
                            } else {
                                page_ids.clone()
                            };
                        // Only two messages (on the LAST page the cap reaches)
                        // carry a flag the baseline lacks, so the scan finds a
                        // couple of changes and stops at the page cap with the
                        // change budget to spare.
                        let list: Vec<Value> = want
                            .iter()
                            .map(|id| {
                                let flagged = id == "m3500" || id == "m3501";
                                json!({
                                    "id": id,
                                    "blobId": "b1",
                                    "threadId": "t1",
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": if flagged { json!({"$seen": true}) } else { json!({}) },
                                    "subject": "hello",
                                    "from": [{"name": "S", "email": "s@example.com"}],
                                    "to": [{"name": "R", "email": "r@example.com"}],
                                    "receivedAt": "2026-11-10T12:00:00Z",
                                    "sentAt": "2026-11-10T12:00:00Z",
                                    "size": 10,
                                    "preview": "hi",
                                    "hasAttachment": false
                                })
                            })
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");
        // Seed an EMPTY baseline for the two changed ids so the scan sees a
        // difference (a flag change) at the last page it visits. Every other id
        // has no baseline row, so it is a first observation (no change).
        for id in ["m3500", "m3501"] {
            state
                .storage
                .upsert_email_keyword(owner, &folder_id, id, &[])
                .await
                .expect("seed baseline");
        }

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>512</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert_eq!(
            text.matches("<t:Update>").count(),
            2,
            "the two changed flags must be delivered as Updates: {text}"
        );
        assert!(
            text.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
            "a scan that stopped at the page cap with entries remaining must mark the range \
             incomplete even though the change budget was not spent: {text}"
        );
    }

    /// A failed `set_ews_sync_state` must FAIL the delta CLOSED (retryable), and the
    /// flag-scan baseline/position must NOT advance: a membership-only
    /// `Email/queryChanges` cannot rediscover a flag-only `<t:Update>`, so
    /// advancing the baseline without the token would lose that edit forever.
    #[tokio::test]
    async fn sync_email_folder_items_fails_closed_when_state_write_fails() {
        let base = spawn_flag_delta_stub(1).await;
        let (state, owner, folder_id) = flag_delta_state(base, 1).await;
        // Make `set_ews_sync_state` fail by removing its table.
        sqlx::query("DROP TABLE ews_sync_state")
            .execute(state.storage.pool())
            .await
            .expect("drop sync state table");

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert!(
            text.contains("ErrorServerBusy"),
            "a failed SyncState write must fail the delta closed: {text}"
        );
        let row = state
            .storage
            .get_email_keyword(owner, &folder_id, "m0")
            .await
            .unwrap()
            .expect("baseline row");
        assert!(
            row.is_empty(),
            "the flag baseline must NOT advance when the token write failed: {row:?}"
        );
    }

    /// Stub a JMAP mailbox of `messages` that pages `Email/query` by
    /// `position`/`limit` (and honours `anchor`/`anchorOffset`, answering
    /// `anchorNotFound` for an unknown anchor). The `Email/get` that follows
    /// returns the ids of the window the last `Email/query` selected. Returns
    /// the base URL.
    async fn spawn_paged_email_stub(messages: Vec<&'static str>) -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;
        use std::sync::Mutex;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            messages: StdArc<Vec<String>>,
            window: StdArc<Mutex<Vec<String>>>,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                match name {
                    "Mailbox/query" => {
                        responses.push(json!([
                            "Mailbox/query",
                            {"accountId":"a","ids":["mbx-inbox"],"total":1},
                            cid
                        ]));
                    }
                    "Email/query" => {
                        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10);
                        let anchor = args.get("anchor").and_then(|v| v.as_str());
                        let start = if let Some(a) = anchor {
                            match ctl.messages.iter().position(|m| m == a) {
                                Some(i) => {
                                    let off = args
                                        .get("anchorOffset")
                                        .and_then(|v| v.as_i64())
                                        .unwrap_or(0);
                                    (i as i64 + off).max(0) as usize
                                }
                                None => {
                                    responses.push(json!([
                                        "error",
                                        {"type":"anchorNotFound"},
                                        cid
                                    ]));
                                    ctl.window.lock().unwrap().clear();
                                    continue;
                                }
                            }
                        } else {
                            args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize
                        };
                        let end = (start + limit as usize).min(ctl.messages.len());
                        let window: Vec<String> =
                            ctl.messages[start.min(ctl.messages.len())..end].to_vec();
                        *ctl.window.lock().unwrap() = window.clone();
                        responses.push(json!([
                            "Email/query",
                            {
                                "accountId":"a",
                                "queryState":"QS1",
                                "ids": window,
                                "total": ctl.messages.len(),
                                "position": start,
                                "canCalculateChanges": true
                            },
                            cid
                        ]));
                    }
                    "Email/get" => {
                        let list: Vec<Value> = ctl
                            .window
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|id| {
                                json!({
                                    "id": id,
                                    "blobId": "b1",
                                    "threadId": "t1",
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": {"$seen": true},
                                    "subject": format!("msg {id}"),
                                    "from": [{"name": "S", "email": "s@example.com"}],
                                    "to": [{"name": "R", "email": "r@example.com"}],
                                    "receivedAt": "2026-11-10T12:00:00Z",
                                    "sentAt": "2026-11-10T12:00:00Z",
                                    "size": 10,
                                    "preview": "hi",
                                    "hasAttachment": false
                                })
                            })
                            .collect();
                        responses.push(json!([
                            "Email/get",
                            {"accountId": "a", "state": "S1", "list": list},
                            cid
                        ]));
                    }
                    _ => responses.push(json!([name, {"accountId":"a"}, cid])),
                }
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl {
            base: base.clone(),
            messages: StdArc::new(messages.into_iter().map(|s| s.to_string()).collect()),
            window: StdArc::new(Mutex::new(Vec::new())),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    async fn paged_email_state(
        base: String,
    ) -> (
        std::sync::Arc<crate::models::AppState>,
        &'static str,
        String,
    ) {
        use std::sync::Arc as StdArc;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        (state, owner, folder_id)
    }

    fn email_prime_request(sync_state: Option<&str>, max_changes: u32) -> String {
        let state_xml = match sync_state {
            Some(s) => format!("<m:SyncState>{s}</m:SyncState>"),
            None => String::new(),
        };
        format!(
            r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId>{state_xml}<m:MaxChangesReturned>{max_changes}</m:MaxChangesReturned></m:SyncFolderItems>"#
        )
    }

    fn extract_email_sync_state(text: &str) -> String {
        text.split("<m:SyncState>")
            .nth(1)
            .and_then(|s| s.split("</m:SyncState>").next())
            .expect("SyncState present")
            .to_string()
    }

    /// A clipped email prime (`MaxChangesReturned` smaller than the mailbox)
    /// must report `IncludesLastItemInRange=false` and hand back a
    /// SELF-DESCRIBING continuation token. Echoing that token resumes the
    /// snapshot (delivering the remaining messages) and reports the drained
    /// query state; echoing it AGAIN re-delivers the SAME page, so a lost
    /// response is retried identically instead of skipping a window.
    #[tokio::test]
    async fn sync_email_prime_continuation_token_resumes_and_replays() {
        let base = spawn_paged_email_stub(vec!["m0", "m1", "m2"]).await;
        let (state, _owner, _folder_id) = paged_email_state(base).await;

        let first = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 2)).await,
        )
        .await;
        assert_eq!(
            first.matches("<t:Create>").count(),
            2,
            "the first window must deliver exactly MaxChangesReturned messages: {first}"
        );
        assert!(
            first.contains("<t:Create>") && first.contains("m0") && first.contains("m1"),
            "the first window must deliver the head of the mailbox: {first}"
        );
        assert!(
            first.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
            "a clipped prime must report IncludesLastItemInRange=false: {first}"
        );
        let token = extract_email_sync_state(&first);
        let decoded =
            decode_prime_continuation_token(&token).expect("the SyncState is a continuation token");
        assert_eq!(
            decoded.0, 2,
            "the token names the index past the delivered page"
        );
        assert_eq!(
            decoded.1.as_deref(),
            Some("m1"),
            "the token pins the last delivered id as the anchor"
        );
        assert_eq!(
            decoded.2, "QS1",
            "the token carries the prime's query state"
        );

        // The continuation delivers the remaining message and hands back the
        // drained query state as the delta base.
        let second = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_prime_request(Some(&token), 2),
            )
            .await,
        )
        .await;
        assert_eq!(
            second.matches("<t:Create>").count(),
            1,
            "the continuation must deliver only the remaining message: {second}"
        );
        assert!(
            second.contains("m2") && !second.contains("m0") && !second.contains("m1"),
            "the continuation must not re-deliver the first window: {second}"
        );
        assert!(
            second.contains("<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"),
            "the drained continuation must report IncludesLastItemInRange=true: {second}"
        );
        assert_eq!(
            extract_email_sync_state(&second),
            "QS1",
            "the drained prime must hand back the query state for the delta feed"
        );

        // Replayability: retrying the SAME continuation token (a lost response)
        // re-derives the SAME page instead of skipping it.
        let retry = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_prime_request(Some(&token), 2),
            )
            .await,
        )
        .await;
        assert!(
            retry.contains("m2") && !retry.contains("m0") && !retry.contains("m1"),
            "a retried continuation token must re-deliver the same page: {retry}"
        );
    }

    /// Two clients priming the same folder each carry their own progress in the
    /// token they were handed: a continuation from one client must not advance
    /// (or consume) the other's. The token is self-describing, so the second
    /// client's continuation re-delivers the SAME page the first client got,
    /// rather than resuming after it and skipping a window.
    #[tokio::test]
    async fn sync_email_prime_continuations_are_independent_per_client() {
        let base = spawn_paged_email_stub(vec!["m0", "m1", "m2", "m3"]).await;
        let (state, _owner, _folder_id) = paged_email_state(base).await;

        // Both clients start with a null SyncState and receive the head page.
        let client_a_head = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 2)).await,
        )
        .await;
        let client_b_head = response_body(
            handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 2)).await,
        )
        .await;
        let token_a = extract_email_sync_state(&client_a_head);
        let token_b = extract_email_sync_state(&client_b_head);

        // Client A continues: m2/m3.
        let a = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_prime_request(Some(&token_a), 2),
            )
            .await,
        )
        .await;
        assert!(
            a.contains("m2") && a.contains("m3"),
            "client A's continuation must deliver its own next window: {a}"
        );

        // Client B continues with ITS token: it must see the SAME next window,
        // not a page advanced past it by client A.
        let b = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_prime_request(Some(&token_b), 2),
            )
            .await,
        )
        .await;
        assert!(
            b.contains("m2") && b.contains("m3") && !b.contains("m0") && !b.contains("m1"),
            "client B's continuation must not be advanced by client A: {b}"
        );
    }

    /// When the continuation's anchor was destroyed mid-prime, the JMAP query
    /// answers `anchorNotFound`; the prime must NOT resume from a numeric
    /// `position` (more than the anchor may have been deleted above the stored
    /// offset, so a numeric resume can skip an undelivered message that is
    /// already inside the prime's query state). It restarts the page from the
    /// HEAD and re-delivers the prefix, which the client deduplicates by ItemId.
    #[tokio::test]
    async fn sync_email_prime_continuation_restarts_from_head_when_anchor_gone() {
        let base = spawn_paged_email_stub(vec!["m0", "m1", "m2"]).await;
        let (state, _owner, _folder_id) = paged_email_state(base).await;
        let token = encode_prime_continuation_token(2, Some("m1-gone"), "QS1");

        let text = response_body(
            handle_sync_folder_items(
                &state,
                &meeting_auth(),
                &email_prime_request(Some(&token), 2),
            )
            .await,
        )
        .await;
        assert_eq!(
            text.matches("<t:Create>").count(),
            2,
            "the head restart must re-deliver the prefix window (m0, m1): {text}"
        );
        assert!(
            text.contains("m0") && text.contains("m1") && !text.contains("m2"),
            "the restart must deliver the head, not the recorded position: {text}"
        );
    }

    /// A SyncState this gateway cannot decode is answered with
    /// `ErrorInvalidSyncStateData` ([MS-OXWSSYNC] §2.2.4.1: the server must
    /// reject a sync state it did not issue) instead of silently re-sending the
    /// whole hierarchy, which would look like a successful delta.
    #[tokio::test]
    async fn sync_folder_hierarchy_rejects_an_undecodable_sync_state() {
        let state = meeting_test_state().await;
        let body = response_body(
            handle_sync_folder_hierarchy(
                &state,
                &meeting_auth(),
                r#"<SyncFolderHierarchy><FolderShape/><SyncState>not-a-gateway-token</SyncState></SyncFolderHierarchy>"#,
            )
            .await,
        )
        .await;
        assert!(
            body.contains("ErrorInvalidSyncStateData"),
            "an undecodable SyncState must be rejected: {body}"
        );
        // An EMPTY SyncState is the documented prime and still succeeds.
        let prime = response_body(
            handle_sync_folder_hierarchy(
                &state,
                &meeting_auth(),
                r#"<SyncFolderHierarchy><FolderShape/><SyncState/></SyncFolderHierarchy>"#,
            )
            .await,
        )
        .await;
        assert!(
            prime.contains("NoError") && prime.contains("<m:Changes>") && prime.contains("Inbox"),
            "an empty SyncState still primes: {prime}"
        );
    }

    /// `GetFolder` on a user-created (JMAP) mail folder must resolve it instead
    /// of failing validation: the FolderId the hierarchy hands the client is the
    /// mailbox id, so a client that reads the folder it just created otherwise
    /// gets `ErrorFolderNotFound`. An id that matches no mailbox stays rejected.
    #[tokio::test]
    async fn get_folder_resolves_a_custom_mailbox_and_rejects_unknown_ids() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", base),
                "uploadUrl": format!("{}/upload/{{accountId}}", base),
                "eventSourceUrl": format!("{}/eventsource", base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(body: String) -> axum::Json<Value> {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                match name {
                    "Mailbox/query" => responses.push(json!([
                        "Mailbox/query",
                        {"accountId":"a","ids":["mbx-inbox","mbx-proj"],"total":2},
                        cid
                    ])),
                    "Mailbox/get" => responses.push(json!([
                        "Mailbox/get",
                        {"accountId":"a","state":"ms","list":[
                            {"id":"mbx-inbox","name":"Inbox","role":"inbox","totalEmails":4,"unreadEmails":2},
                            {"id":"mbx-proj","name":"Projects","parentId":"mbx-inbox","totalEmails":7,"unreadEmails":1}
                        ],"notFound":[]},
                        cid
                    ])),
                    _ => {}
                }
            }
            axum::Json(json!({"methodResponses": responses}))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

        let body = response_body(
            handle_get_folder(
                &state,
                &meeting_auth(),
                r#"<GetFolder><FolderShape/><FolderIds><t:FolderId Id="mbx-proj"/></FolderIds></GetFolder>"#,
            )
            .await,
        )
        .await;
        assert!(
            body.contains(r#"Id="mbx-proj""#) && body.contains("Projects"),
            "the custom folder must be rendered: {body}"
        );
        assert!(
            body.contains(r#"Id="mbx-inbox""#),
            "the parent is the real mailbox parent: {body}"
        );
        assert!(
            body.contains("<t:DisplayName>Projects</t:DisplayName>"),
            "{body}"
        );

        let unknown = response_body(
            handle_get_folder(
                &state,
                &meeting_auth(),
                r#"<GetFolder><FolderShape/><FolderIds><t:FolderId Id="mbx-gone"/></FolderIds></GetFolder>"#,
            )
            .await,
        )
        .await;
        assert!(
            unknown.contains("ErrorFolderNotFound"),
            "an unknown folder id stays rejected: {unknown}"
        );
    }

    /// §2: a user-created (EAS `FolderCreate`) mail folder must appear in the
    /// EWS folder hierarchy and its later deletion must reach an already-primed
    /// client as a `<t:Delete>` — the hierarchy previously reported only the
    /// built-in folders and answered every follow-up with no changes.
    #[tokio::test]
    async fn sync_folder_hierarchy_includes_custom_folders_and_journaled_deletes() {
        let state = meeting_test_state().await;
        let owner = "user@example.com";
        let seed =
            |server_id: &'static str, name: &'static str| crate::storage::FolderUpsertParams {
                owner,
                server_id,
                parent_id: "0",
                display_name: name,
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: server_id,
            };
        state
            .storage
            .upsert_folder_journaled(seed("mb-projects", "Projects"), "folder-add")
            .await
            .expect("seed custom folder");
        // A Type 13 (calendar collection) folder is NOT an EWS folder.
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    folder_type: 13,
                    backend_kind: "caldav",
                    ..seed("https://dav.example/cal/u/Team/", "Team")
                },
                "folder-add",
            )
            .await
            .expect("seed calendar folder");

        let prime = response_body(
            handle_sync_folder_hierarchy(
                &state,
                &meeting_auth(),
                r#"<SyncFolderHierarchy><FolderShape/><SyncState/></SyncFolderHierarchy>"#,
            )
            .await,
        )
        .await;
        assert!(
            prime.contains(r#"<t:FolderId Id="mb-projects""#),
            "the prime must list the custom mail folder: {prime}"
        );
        assert!(prime.contains("Projects"), "{prime}");
        assert!(
            !prime.contains("Team"),
            "a calendar collection must not be advertised as a mail folder: {prime}"
        );
        assert!(
            prime.contains("Top of Information Store") && prime.contains("<t:CalendarFolder>"),
            "the built-in hierarchy is still rendered: {prime}"
        );
        let token = extract_first_tag_text(&prime, b"SyncState").expect("SyncState");

        // A journaled delete must reach the already-primed client.
        state
            .storage
            .delete_folders_journaled(owner, &["mb-projects".to_string()])
            .await
            .expect("delete custom folder");
        let delta = response_body(
            handle_sync_folder_hierarchy(
                &state,
                &meeting_auth(),
                &format!(
                    "<SyncFolderHierarchy><FolderShape/><SyncState>{}</SyncState></SyncFolderHierarchy>",
                    xml_escape(&token)
                ),
            )
            .await,
        )
        .await;
        assert!(
            delta.contains(r#"<t:Delete><t:FolderId Id="mb-projects""#),
            "the journaled delete must be reported: {delta}"
        );
        assert!(
            !delta.contains("Top of Information Store") && !delta.contains("Projects"),
            "a delta must not re-send the whole hierarchy: {delta}"
        );
    }

    /// A folder created AND deleted between two polls was never on the client:
    /// the delta must report neither a `<t:Create>` nor a `<t:Delete>` for it. A
    /// folder the client already had still gets exactly ONE `<t:Delete>` even
    /// when an update precedes the delete in the same window.
    #[tokio::test]
    async fn sync_folder_hierarchy_coalesces_within_one_window() {
        let state = meeting_test_state().await;
        let owner = "user@example.com";
        let seed =
            |server_id: &'static str, name: &'static str| crate::storage::FolderUpsertParams {
                owner,
                server_id,
                parent_id: "0",
                display_name: name,
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: server_id,
            };
        let empty_prime =
            r#"<SyncFolderHierarchy><FolderShape/><SyncState/></SyncFolderHierarchy>"#;
        let prime =
            response_body(handle_sync_folder_hierarchy(&state, &meeting_auth(), empty_prime).await)
                .await;
        let token0 = extract_first_tag_text(&prime, b"SyncState").expect("SyncState");
        let delta = |token: &str| {
            format!(
                "<SyncFolderHierarchy><FolderShape/><SyncState>{}</SyncState></SyncFolderHierarchy>",
                xml_escape(token)
            )
        };

        // Created and deleted inside ONE window: net no-op for this client.
        state
            .storage
            .upsert_folder_journaled(seed("mb-temp", "Temp"), "folder-add")
            .await
            .expect("create");
        state
            .storage
            .delete_folders_journaled(owner, &["mb-temp".to_string()])
            .await
            .expect("delete");
        let text = response_body(
            handle_sync_folder_hierarchy(&state, &meeting_auth(), &delta(&token0)).await,
        )
        .await;
        assert!(
            !text.contains("mb-temp"),
            "a folder created and deleted in one window must not be reported at all: {text}"
        );
        assert!(
            text.contains("<m:Changes></m:Changes>"),
            "no changes: {text}"
        );
        let token1 = extract_first_tag_text(&text, b"SyncState").expect("SyncState");

        // A folder the client HAS (create delivered by the previous delta) that
        // is updated and then deleted in the next window: one Delete, no Update.
        state
            .storage
            .upsert_folder_journaled(seed("mb-keep", "Keep"), "folder-add")
            .await
            .expect("create keep");
        let created = response_body(
            handle_sync_folder_hierarchy(&state, &meeting_auth(), &delta(&token1)).await,
        )
        .await;
        assert!(
            created.contains(r#"<t:Create>"#) && created.contains("Keep"),
            "{created}"
        );
        let token2 = extract_first_tag_text(&created, b"SyncState").expect("SyncState");

        state
            .storage
            .update_folder_journaled(owner, "mb-keep", None, Some("Renamed"))
            .await
            .expect("rename");
        state
            .storage
            .delete_folders_journaled(owner, &["mb-keep".to_string()])
            .await
            .expect("delete keep");
        let removed = response_body(
            handle_sync_folder_hierarchy(&state, &meeting_auth(), &delta(&token2)).await,
        )
        .await;
        assert_eq!(
            removed
                .matches(r#"<t:Delete><t:FolderId Id="mb-keep""#)
                .count(),
            1,
            "exactly one Delete for the known folder: {removed}"
        );
        assert!(
            !removed.contains("<t:Update>"),
            "the pending update must be superseded by the delete: {removed}"
        );
    }

    /// A prime must FAIL CLOSED when the journal head/prune-floor pair cannot be
    /// read: citing a guessed baseline would either be below the prune floor
    /// (every later delta rejected as stale, so the client re-primes forever) or
    /// ahead of the journal (dropping the changes in between).
    #[tokio::test]
    async fn calendar_prime_fails_closed_when_prune_floor_is_unavailable() {
        let state = meeting_test_state().await;
        sqlx::query("DROP TABLE journal_prune_state")
            .execute(state.storage.pool())
            .await
            .expect("drop prune state table");

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let text =
            response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
        assert!(
            text.contains("ErrorServerBusy"),
            "an unreadable prune floor must fail the prime retryably: {text}"
        );
    }
    /// C1: the delta fetches a phase's messages in ONE batched `Email/get`
    /// instead of one per message, indexes the response by `Email.id` (never by
    /// position) and still renders in the ORIGINAL id order.
    ///
    /// The stub deliberately returns the list REVERSED, so a positional
    /// implementation would emit the Creates backwards.
    #[tokio::test]
    async fn sync_email_folder_items_batches_one_get_per_phase() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            reverse: bool,
            calls: StdArc<std::sync::Mutex<Vec<Vec<String>>>>,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [
                            {"id": "m0", "index": 0},
                            {"id": "m1", "index": 1},
                            {"id": "m2", "index": 2},
                        ],
                        "removed": [],
                    }),
                    // The bounded flag scan sees an empty mailbox, so the only
                    // `Email/get` calls in this test are the phase fetches.
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": [],
                        "total": 0,
                        "position": 0,
                    }),
                    "Email/get" => {
                        let mut ids: Vec<String> = args
                            .get("ids")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        ctl.calls.lock().unwrap().push(ids.clone());
                        if ctl.reverse {
                            ids.reverse();
                        }
                        let list: Vec<Value> = ids
                            .iter()
                            .map(|id| {
                                json!({
                                    "id": id,
                                    "blobId": "b1",
                                    "threadId": "t1",
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": {},
                                    "subject": format!("s-{id}"),
                                    "from": [{"name": "S", "email": "s@example.com"}],
                                    "to": [{"name": "R", "email": "r@example.com"}],
                                    "receivedAt": "2026-11-10T12:00:00Z",
                                    "sentAt": "2026-11-10T12:00:00Z",
                                    "size": 10,
                                    "preview": "hi",
                                    "hasAttachment": false
                                })
                            })
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let calls = StdArc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl {
            base: base.clone(),
            reverse: true,
            calls: calls.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;

        let calls = calls.lock().unwrap().clone();
        assert_eq!(
            calls.iter().filter(|ids| ids.len() == 1).count(),
            0,
            "no per-message Email/get may remain: {calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|ids| ids.len() == 3).count(),
            1,
            "the three changed ids must arrive in ONE batched Email/get: {calls:?}"
        );
        assert_eq!(
            text.matches("<t:Create>").count(),
            3,
            "every added id must render a Create: {text}"
        );
        let p0 = text.find("s-m0").expect("m0 rendered");
        let p1 = text.find("s-m1").expect("m1 rendered");
        let p2 = text.find("s-m2").expect("m2 rendered");
        assert!(
            p0 < p1 && p1 < p2,
            "Creates must follow the ORIGINAL id order even though the backend \
             returned the list reversed: {text}"
        );
        assert_eq!(
            state
                .storage
                .get_ews_sync_state(owner, &folder_id)
                .await
                .unwrap()
                .as_deref(),
            Some("S1"),
            "the delivered delta must advance the stored SyncState"
        );
    }

    /// C1: an id missing from a batched `Email/get` response is treated exactly
    /// as the per-id `Ok(None)` branch did — no command for it, no flag-baseline
    /// row (the client never received it) — while the ids the batch DID return
    /// render normally and seed their baselines.
    #[tokio::test]
    async fn sync_email_folder_items_batch_partial_absence_is_undelivered() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [
                            {"id": "m0", "index": 0},
                            {"id": "m1", "index": 1},
                        ],
                        "removed": [],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": [],
                        "total": 0,
                        "position": 0,
                    }),
                    // m1 vanished between the membership feed and the fetch.
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [{
                            "id": "m0",
                            "blobId": "b1",
                            "threadId": "t1",
                            "mailboxIds": {"mbx-inbox": true},
                            "keywords": {"$seen": true},
                            "subject": "s-m0",
                            "from": [{"name": "S", "email": "s@example.com"}],
                            "to": [{"name": "R", "email": "r@example.com"}],
                            "receivedAt": "2026-11-10T12:00:00Z",
                            "sentAt": "2026-11-10T12:00:00Z",
                            "size": 10,
                            "preview": "hi",
                            "hasAttachment": false
                        }],
                        "notFound": ["m1"]
                    }),
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = owner_from_username("user@example.com");
        let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
        state
            .storage
            .set_ews_sync_state(owner, &folder_id, "S0")
            .await
            .expect("persist delta state");

        let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
        let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
        let text = response_body(resp).await;

        assert!(
            text.contains("ResponseClass=\"Success\""),
            "a vanished id is not an error: {text}"
        );
        assert_eq!(
            text.matches("<t:Create>").count(),
            1,
            "only the id the batch returned may render: {text}"
        );
        assert!(text.contains("s-m0"), "the returned message must render");
        assert!(
            !text.contains("s-m1"),
            "an id absent from the batch must not render: {text}"
        );
        assert!(
            state
                .storage
                .get_email_keyword(owner, &folder_id, "m0")
                .await
                .unwrap()
                .is_some(),
            "a delivered Create must seed its flag baseline"
        );
        assert!(
            state
                .storage
                .get_email_keyword(owner, &folder_id, "m1")
                .await
                .unwrap()
                .is_none(),
            "an id the client never received must not get a baseline row"
        );
        assert_eq!(
            state
                .storage
                .get_ews_sync_state(owner, &folder_id)
                .await
                .unwrap()
                .as_deref(),
            Some("S1"),
            "the window is still acknowledged"
        );
    }

    #[test]
    fn include_mime_content_shape_parsing_is_xs_boolean() {
        assert!(include_mime_content_requested(
            "<m:GetItem><m:ItemShape><t:IncludeMimeContent>true</t:IncludeMimeContent></m:ItemShape></m:GetItem>"
        ));
        assert!(include_mime_content_requested(
            "<m:GetItem><m:ItemShape><t:IncludeMimeContent>1</t:IncludeMimeContent></m:ItemShape></m:GetItem>"
        ));
        assert!(!include_mime_content_requested(
            "<m:GetItem><m:ItemShape><t:IncludeMimeContent>false</t:IncludeMimeContent></m:ItemShape></m:GetItem>"
        ));
        assert!(!include_mime_content_requested(
            "<m:GetItem><m:ItemShape/></m:GetItem>"
        ));
    }

    fn contact_with_photo() -> crate::vcard::Vcard {
        let vcard_text = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jane Doe\r\nORG:Acme;Engineering\r\nTITLE:Engineer\r\nTEL:+15550100\r\nEMAIL:jane@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgo=\r\nEND:VCARD\r\n";
        crate::vcard::parse_vcard_from_data(vcard_text).expect("vcard parses")
    }

    #[test]
    fn render_ews_contact_exposes_picture_for_all_properties_only() {
        let v = contact_with_photo();
        let default = render_ews_contact("contact-1", "ck", &v, ItemShape::Default, false, false);
        assert!(
            default.contains("<t:HasPicture>true</t:HasPicture>"),
            "{default}"
        );
        assert!(!default.contains("<t:Photo>"), "{default}");

        let all = render_ews_contact(
            "contact-1",
            "ck",
            &v,
            ItemShape::AllProperties,
            false,
            false,
        );
        assert!(all.contains("<t:HasPicture>true</t:HasPicture>"), "{all}");
        assert!(all.contains("<t:Photo>iVBORw0KGgo=</t:Photo>"), "{all}");

        // [MS-OXWSCONT] §3.1.4.1.3.1 `ContactItemType` is an `xs:sequence`:
        // DisplayName, CompanyName, EmailAddresses, PhoneNumbers, JobTitle,
        // HasPicture, Notes, Photo. Emitting them in any other order is
        // schema-invalid, so pin the order rather than just the presence.
        let order = [
            "<t:DisplayName>",
            "<t:CompanyName>",
            "<t:EmailAddresses>",
            "<t:PhoneNumbers>",
            "<t:JobTitle>",
            "<t:HasPicture>",
            "<t:Photo>",
        ];
        let mut last = 0;
        for element in order {
            let at = all
                .find(element)
                .unwrap_or_else(|| panic!("{element} missing from {all}"));
            assert!(
                at >= last,
                "{element} is out of the ContactItemType sequence order: {all}"
            );
            last = at;
        }

        let id_only = render_ews_contact("contact-1", "ck", &v, ItemShape::IdOnly, false, false);
        assert!(!id_only.contains("HasPicture"), "{id_only}");

        // An explicit `contacts:HasPicture` under IdOnly selects the
        // INDICATOR alone — never the photo bytes.
        let indicator = render_ews_contact("contact-1", "ck", &v, ItemShape::IdOnly, false, true);
        assert!(
            indicator.contains("<t:HasPicture>true</t:HasPicture>"),
            "{indicator}"
        );
        assert!(!indicator.contains("<t:Photo>"), "{indicator}");

        // [MS-OXWSXPROP]: an explicit `contacts:Photo` FieldURI wins over the
        // base shape, so an IdOnly/Default request still receives the photo.
        for shape in [ItemShape::IdOnly, ItemShape::Default] {
            let explicit = render_ews_contact("contact-1", "ck", &v, shape, true, false);
            assert!(
                explicit.contains("<t:Photo>iVBORw0KGgo=</t:Photo>"),
                "{explicit}"
            );
            assert!(
                explicit.contains("<t:HasPicture>true</t:HasPicture>"),
                "{explicit}"
            );
        }
    }

    /// The explicit-field probe must match only a `contacts:Photo` FieldURI.
    #[test]
    fn requested_contact_photo_matches_the_field_uri() {
        let body = r#"<t:AdditionalProperties><t:FieldURI FieldURI="contacts:Photo"/></t:AdditionalProperties>"#;
        assert!(requested_contact_photo(body));
        let other = r#"<t:AdditionalProperties><t:FieldURI FieldURI="contacts:DisplayName"/></t:AdditionalProperties>"#;
        assert!(!requested_contact_photo(other));
        assert!(!requested_contact_photo(
            "<t:BaseShape>Default</t:BaseShape>"
        ));
        // A COMMENT mentioning the field must not select it...
        assert!(!requested_contact_photo(
            r#"<t:AdditionalProperties><!-- contacts:Photo --></t:AdditionalProperties>"#
        ));
        // ...and the entity-encoded attribute value names the same property.
        assert!(requested_contact_photo(
            r#"<t:FieldURI FieldURI="contacts:Ph&#111;to"/>"#
        ));
        // A prefix on the element/attribute is irrelevant (local names).
        assert!(requested_contact_photo(
            r#"<a:FieldURI FieldURI="contacts:Photo"/>"#
        ));
        assert!(!requested_contact_photo(
            r#"<t:FieldURI FieldURI="contacts:PhotoAlbum"/>"#
        ));
        // HasPicture is its own selectable field, tracked separately.
        assert!(requested_field_uri(
            r#"<t:FieldURI FieldURI="contacts:HasPicture"/>"#,
            "contacts:HasPicture"
        ));
        assert!(!requested_contact_photo(
            r#"<t:FieldURI FieldURI="contacts:HasPicture"/>"#
        ));
    }

    /// [MS-OXWOOF] §3.1.4.2.3: a request missing `InternalReply` or
    /// `ExternalReply` MUST answer `ErrorInvalidUserOofSettings`; an EMPTY reply
    /// element is a legitimate cleared reply and must not be rejected.
    #[tokio::test]
    async fn set_user_oof_settings_requires_both_reply_elements() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let missing_external = concat!(
            "<m:SetUserOofSettingsRequest><t:UserOofSettings>",
            "<t:OofState>Enabled</t:OofState><t:ExternalAudience>None</t:ExternalAudience>",
            "<t:InternalReply><t:Message>Away</t:Message></t:InternalReply>",
            "</t:UserOofSettings></m:SetUserOofSettingsRequest>"
        );
        let resp = handle_set_user_oof_settings(&state, &auth, missing_external).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("ErrorInvalidUserOofSettings"),
            "a missing ExternalReply must be rejected: {text}"
        );

        // Presence is what counts: an empty (or self-closing) reply element is
        // a valid cleared body and reaches the backend path.
        let empty_replies = concat!(
            "<m:SetUserOofSettingsRequest><t:UserOofSettings>",
            "<t:OofState>Disabled</t:OofState><t:ExternalAudience>None</t:ExternalAudience>",
            "<t:InternalReply/><t:ExternalReply><t:Message></t:Message></t:ExternalReply>",
            "</t:UserOofSettings></m:SetUserOofSettingsRequest>"
        );
        let resp = handle_set_user_oof_settings(&state, &auth, empty_replies).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("ErrorInvalidUserOofSettings"),
            "empty reply elements are present, not missing: {text}"
        );
    }

    /// The pre-dispatch error paths (`validate_schema`, …) route through the
    /// generic renderer, but these two operations' response element IS the
    /// response message type, so the error must not gain a
    /// `<ResponseMessages>` wrapper either.
    #[tokio::test]
    async fn photo_operation_errors_use_the_direct_response_shape() {
        for action in [EwsAction::GetUserPhoto, EwsAction::SetUserPhoto] {
            let resp = operation_error_response(
                &action,
                "ErrorSchemaValidation",
                "boom",
                axum::http::StatusCode::BAD_REQUEST,
            );
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes);
            let name = if matches!(action, EwsAction::GetUserPhoto) {
                "GetUserPhoto"
            } else {
                "SetUserPhoto"
            };
            assert!(
                text.contains(&format!("<m:{name}Response ")),
                "{name} error must use the direct shape: {text}"
            );
            assert!(
                !text.contains("<m:ResponseMessages>"),
                "{name} has no ResponseMessages wrapper: {text}"
            );
            assert!(
                text.contains(r#"ResponseClass="Error""#)
                    && text.contains("<m:ResponseCode>ErrorSchemaValidation</m:ResponseCode>"),
                "{name} error code missing: {text}"
            );
            let text_at = text.find("<m:MessageText>").expect("MessageText");
            let code_at = text.find("<m:ResponseCode>").expect("ResponseCode");
            assert!(
                text_at < code_at,
                "ResponseMessageType orders MessageText before ResponseCode: {text}"
            );
        }
    }

    #[tokio::test]
    async fn set_user_photo_round_trips_through_get_user_photo() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let set_body = format!(
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{png}</m:Content></m:SetUserPhoto>"
        );
        let resp = handle_set_user_photo(&state, &auth, &set_body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("<m:SetUserPhotoResponse xmlns:m=")
                && text.contains(r#"ResponseClass="Success""#),
            "the response element IS the response message type (no wrapper): {text}"
        );

        let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>";
        let resp = handle_get_user_photo(&state, &auth, get_body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("<m:GetUserPhotoResponse xmlns:m=")
                && text.contains(r#"ResponseClass="Success""#),
            "the response element IS the response message type (no wrapper): {text}"
        );
        // [MS-OXWSCONT] §3.1.4.7.3.2: the sequence is HasChanged, PictureData,
        // ContentType — a schema-validating client rejects any other order.
        let changed_at = text
            .find("<m:HasChanged>true</m:HasChanged>")
            .expect("HasChanged");
        let data_at = text
            .find(&format!("<m:PictureData>{png}</m:PictureData>"))
            .expect("PictureData");
        let ctype_at = text.find("<m:ContentType>").expect("ContentType");
        assert!(
            changed_at < data_at && data_at < ctype_at,
            "GetUserPhotoResponse children are out of schema order: {text}"
        );
        assert!(
            text.contains("<m:ContentType>image/png</m:ContentType>"),
            "the stored MIME type is reported so the client can render it: {text}"
        );
    }

    /// [MS-OXWSPHOTO] §3.1.5.1.1 — the REST form of `GetUserPhoto`, the target
    /// of Autodiscover's `InternalPhotosUrl`/`ExternalPhotosUrl`. The
    /// status/header contract is the §3.1.5 table: 200 + image + `ETag`, 304 on
    /// a matching `If-None-Match`, 400 for malformed syntax, 404 when no image
    /// is available.
    #[tokio::test]
    async fn rest_get_user_photo_serves_image_with_etag_and_revalidates() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let png = STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
        state
            .storage
            .set_user_photo("user@example.com", &png, "image/png")
            .await
            .unwrap();

        let resp = user_photo_http_response(&state, &auth, "user@example.com", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get("etag")
            .expect("an ETag is always sent with the image")
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            etag.starts_with('"') && etag.ends_with('"'),
            "RFC 7232 §2.3 requires a quoted strong validator: {etag}"
        );
        assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), png.as_slice(), "the image is the payload");

        // A revalidation with the same validator is a 304 carrying the ETag.
        let resp = user_photo_http_response(&state, &auth, "user@example.com", Some(&etag)).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag);

        // A weak validator matches (RFC 7232 §3.2 weak comparison), a list is
        // scanned, `*` matches any representation, and an unrelated validator
        // revalidates to a full 200.
        let weak = format!("W/{etag}");
        let resp = user_photo_http_response(&state, &auth, "user@example.com", Some(&weak)).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        let resp =
            user_photo_http_response(&state, &auth, "user@example.com", Some("\"other\", *")).await;
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        let resp =
            user_photo_http_response(&state, &auth, "user@example.com", Some("\"other\"")).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// §3.1.5: 404 when no image is available (also the answer for an address
    /// with no mailbox, so the resource cannot enumerate accounts) and 400 for
    /// a malformed address.
    #[tokio::test]
    async fn rest_get_user_photo_absent_and_malformed() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        // A tombstone row is an explicit clear, so the answer is 404 and the
        // lazy contact-photo seed does not resurrect it.
        state
            .storage
            .set_user_photo("cleared@example.com", &[], "image/png")
            .await
            .unwrap();
        let resp = user_photo_http_response(&state, &auth, "cleared@example.com", None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let resp = user_photo_http_response(&state, &auth, "not-an-address", None).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn photo_etag_changes_only_with_the_bytes() {
        assert_eq!(photo_etag(b"abc"), photo_etag(b"abc"));
        assert_ne!(photo_etag(b"abc"), photo_etag(b"abd"));
    }

    /// AUDIT.MD §28: a photo resolved from the REQUESTER's address book is
    /// private contact data. Serving it to the requester is fine, but it must
    /// NOT be persisted under the target address — that would publish one
    /// user's contact photo to everyone (and bypass `SetUserPhoto`'s
    /// owner-only rule). Only the owner seeds the shared store.
    #[tokio::test]
    async fn get_user_photo_does_not_publish_another_users_contact_photo() {
        use axum::routing::any;

        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let vcard = format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b1\r\nFN:Bob\r\nEMAIL:bob@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:{png}\r\nEND:VCARD\r\n"
        );
        let multistatus = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
  <d:response>
    <d:href>/dav/card/alice/contacts/bob.vcf</d:href>
    <d:propstat><d:prop>
      <d:getetag>"e1"</d:getetag>
      <card:address-data>{}</card:address-data>
    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#,
            vcard
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = multistatus.clone();
        let app = axum::Router::new().route(
            "/{*path}",
            any(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

        let get_body = "<m:GetUserPhoto><m:Email>bob@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>";

        // Alice (the requester) sees her own contact photo of Bob...
        let alice = AuthContext {
            username: "alice@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let resp = handle_get_user_photo(&state, &alice, get_body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");
        assert!(
            text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
            "{text}"
        );
        // ...but it is NOT published under Bob's address.
        assert!(
            state
                .storage
                .get_user_photo("bob@example.com")
                .await
                .unwrap()
                .is_none(),
            "another user's contact photo must never be persisted as Bob's photo"
        );

        // Bob asking for his own photo may seed the shared store.
        let bob = AuthContext {
            username: "bob@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let resp = handle_get_user_photo(&state, &bob, get_body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");
        assert!(
            state
                .storage
                .get_user_photo("bob@example.com")
                .await
                .unwrap()
                .is_some(),
            "the owner may seed the shared photo store"
        );
    }

    /// `SetUserPhoto` with an EXPLICIT empty `Content` clears the stored photo
    /// (the only avatar the gateway has); a MISSING element stays a malformed
    /// request. `GetUserPhoto` then reports `HasChanged=false`.
    #[tokio::test]
    async fn set_user_photo_clears_on_empty_content() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let body = |content: &str| {
            format!("<m:SetUserPhoto><m:Email>user@example.com</m:Email>{content}</m:SetUserPhoto>")
        };
        let text_of = |resp: Response| async move {
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        };

        let text = text_of(
            handle_set_user_photo(
                &state,
                &auth,
                &body(&format!("<m:Content>{png}</m:Content>")),
            )
            .await,
        )
        .await;
        assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

        // A missing Content element is malformed, not a removal.
        let text = text_of(handle_set_user_photo(&state, &auth, &body("")).await).await;
        assert!(text.contains("ErrorInvalidRequest"), "{text}");

        let text =
            text_of(handle_set_user_photo(&state, &auth, &body("<m:Content></m:Content>")).await)
                .await;
        assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

        let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>";
        let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
        assert!(
            text.contains("<m:HasChanged>false</m:HasChanged>"),
            "{text}"
        );
        assert!(
            !text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn set_user_photo_rejects_malformed_input() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();

        let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>not-an-email</m:Email><m:Content>iVBORw0KGgo=</m:Content></m:SetUserPhoto>",
        )
        .await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("ErrorInvalidSmtpAddress"), "{text}");

        let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>!!!not-base64!!!</m:Content></m:SetUserPhoto>",
        )
        .await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("ErrorInvalidRequest"), "{text}");
    }

    /// A payload that is not an image must be rejected, not stored: sniffing
    /// would label arbitrary bytes `image/jpeg` and replace a usable photo
    /// with data the client cannot render.
    #[tokio::test]
    async fn set_user_photo_rejects_non_image_content() {
        use base64::Engine as _;
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let set = |content: &str| {
            format!(
                "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{content}</m:Content></m:SetUserPhoto>"
            )
        };
        let resp = handle_set_user_photo(&state, &auth, &set(png)).await;
        let text = String::from_utf8_lossy(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .to_string();
        assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

        let garbage = base64::engine::general_purpose::STANDARD.encode(b"hello");
        let resp = handle_set_user_photo(&state, &auth, &set(&garbage)).await;
        let text = String::from_utf8_lossy(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .to_string();
        assert!(
            text.contains("ErrorInvalidRequest"),
            "a non-image payload must be rejected: {text}"
        );

        // The previously stored photo survives the rejected write.
        let resp = handle_get_user_photo(
            &state,
            &auth,
            "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>",
        )
        .await;
        let text = String::from_utf8_lossy(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .to_string();
        assert!(
            text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
            "the rejected write must not replace the stored photo: {text}"
        );
    }

    /// `[MS-OXWSCONT]` types `SetUserPhotoResponse`/`GetUserPhotoResponse` as
    /// response message types directly: `ResponseClass` on the ROOT element and
    /// `ResponseCode` beneath it, with no `ResponseMessages` wrapper.
    #[tokio::test]
    async fn photo_responses_use_the_direct_schema_shape() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

        let resp = handle_set_user_photo(
            &state,
            &auth,
            &format!(
                "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{png}</m:Content></m:SetUserPhoto>"
            ),
        )
        .await;
        let ok = String::from_utf8_lossy(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .to_string();
        assert!(
            ok.contains("<m:SetUserPhotoResponse")
                && ok.contains(r#"ResponseClass="Success""#)
                && !ok.contains("ResponseMessages"),
            "{ok}"
        );

        // The error path uses the same direct shape.
        let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>!!!not-base64!!!</m:Content></m:SetUserPhoto>",
        )
        .await;
        let err = String::from_utf8_lossy(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .to_string();
        assert!(
            err.contains(r#"<m:SetUserPhotoResponse"#)
                && err.contains(r#"ResponseClass="Error""#)
                && err.contains("<m:ResponseCode>ErrorInvalidRequest</m:ResponseCode>")
                && !err.contains("ResponseMessages"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn set_user_photo_rejects_another_users_address() {
        let state = meeting_test_state().await;
        let auth = meeting_auth();
        let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>someone-else@example.com</m:Email><m:Content>iVBORw0KGgo=</m:Content></m:SetUserPhoto>",
        )
        .await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("ErrorAccessDenied"), "{text}");
    }

    /// `<m:Content/>` is the SELF-CLOSING spelling of the empty element the
    /// client uses to remove its photo. It must clear (not read as a missing
    /// element), and the clear must be a TOMBSTONE: a later `GetUserPhoto`
    /// must not re-seed the removed photo from the owner's contact.
    #[tokio::test]
    async fn set_user_photo_self_closing_content_clears_and_suppresses_contact_seed() {
        use axum::routing::any;

        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let vcard = format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b1\r\nFN:Bob\r\nEMAIL:user@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:{png}\r\nEND:VCARD\r\n"
        );
        let multistatus = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
  <d:response>
    <d:href>/dav/card/user/contacts/self.vcf</d:href>
    <d:propstat><d:prop>
      <d:getetag>"e1"</d:getetag>
      <card:address-data>{}</card:address-data>
    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#,
            vcard
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/{*path}",
            any(move || {
                let body = multistatus.clone();
                async move { body }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let text_of = |resp: Response| async move {
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:GetUserPhoto>";

        // The contact photo resolves lazily (and seeds the store, owner path).
        let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
        assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");

        // A self-closing Content element clears the photo.
        let text = text_of(
            handle_set_user_photo(
                &state,
                &auth,
                "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content/></m:SetUserPhoto>",
            )
            .await,
        )
        .await;
        assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

        // The clear SURVIVES: the lazy contact seed must not resurrect it.
        let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
        assert!(
            text.contains("<m:HasChanged>false</m:HasChanged>"),
            "a cleared photo must stay cleared, got: {text}"
        );
        assert!(
            !text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
            "{text}"
        );

        // An explicit upload replaces the tombstone.
        let text = text_of(
            handle_set_user_photo(
                &state,
                &auth,
                &format!("<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{png}</m:Content></m:SetUserPhoto>"),
            )
            .await,
        )
        .await;
        assert!(text.contains(r#"ResponseClass="Success""#), "{text}");
        let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
        assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");
    }

    /// A backend OUTAGE during the lazy contact-photo lookup must not be
    /// reported as "this address has no photo": the client caches that answer.
    /// The response is the retryable `ErrorServerBusy` operation error.
    #[tokio::test]
    async fn get_user_photo_contact_lookup_failure_is_retryable() {
        use axum::routing::any;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/{*path}",
            any(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:GetUserPhoto>";
        let resp = handle_get_user_photo(&state, &auth, get_body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("ErrorServerBusy"), "{text}");
        assert!(text.contains(r#"ResponseClass="Error""#), "{text}");
        assert!(
            !text.contains("<m:HasChanged>false</m:HasChanged>"),
            "{text}"
        );
    }
}
