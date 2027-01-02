// src/wbxml.rs
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use crate::util::resolve_xml_reference_strict;
use anyhow::{Result, anyhow};
use base64::Engine;
use bytes::{Bytes, BytesMut};
use smallvec::SmallVec;
use std::fmt::Write as _;
use std::ops::Range;

const SWITCH_PAGE: u8 = 0x00;
const END: u8 = 0x01;
const ENTITY: u8 = 0x02;
const STR_I: u8 = 0x03;
const LITERAL: u8 = 0x04;
const STR_T: u8 = 0x83;
const OPAQUE: u8 = 0xC3;

static TAG_TO_NAME: phf::Map<[u8; 2], &'static str> = phf::phf_map! {
    // Code page 0: AirSync ([MS-ASWBXML] v20250520 §2.1.2.1.1)
    [0u8, 0x05u8] => "Sync",
    [0u8, 0x06u8] => "Responses",
    [0u8, 0x07u8] => "Add",
    [0u8, 0x08u8] => "Change",
    [0u8, 0x09u8] => "Delete",
    [0u8, 0x0Au8] => "Fetch",
    [0u8, 0x0Bu8] => "SyncKey",
    [0u8, 0x0Cu8] => "ClientId",
    [0u8, 0x0Du8] => "ServerId",
    [0u8, 0x0Eu8] => "Status",
    [0u8, 0x0Fu8] => "Collection",
    [0u8, 0x10u8] => "Class",
    [0u8, 0x12u8] => "CollectionId",
    [0u8, 0x13u8] => "GetChanges",
    [0u8, 0x14u8] => "MoreAvailable",
    [0u8, 0x15u8] => "WindowSize",
    [0u8, 0x16u8] => "Commands",
    [0u8, 0x17u8] => "Options",
    [0u8, 0x18u8] => "FilterType",
    [0u8, 0x19u8] => "Truncation",
    [0u8, 0x1Bu8] => "Conflict",
    [0u8, 0x1Cu8] => "Collections",
    [0u8, 0x1Du8] => "ApplicationData",
    [0u8, 0x1Eu8] => "DeletesAsMoves",
    [0u8, 0x20u8] => "Supported",
    [0u8, 0x21u8] => "SoftDelete",
    [0u8, 0x22u8] => "MIMESupport",
    [0u8, 0x23u8] => "MIMETruncation",
    [0u8, 0x24u8] => "Wait",
    [0u8, 0x25u8] => "Limit",
    [0u8, 0x26u8] => "Partial",
    [0u8, 0x27u8] => "ConversationMode",
    [0u8, 0x28u8] => "MaxItems",
    [0u8, 0x29u8] => "HeartbeatInterval",
    // Code page 1: Contacts ([MS-ASWBXML] v20250520 §2.1.2.1.2)
    [1u8, 0x05u8] => "Contacts:Anniversary",
    [1u8, 0x06u8] => "Contacts:AssistantName",
    [1u8, 0x07u8] => "Contacts:AssistantPhoneNumber",
    [1u8, 0x08u8] => "Contacts:Birthday",
    [1u8, 0x09u8] => "Contacts:Body",
    [1u8, 0x0Au8] => "Contacts:BodySize",
    [1u8, 0x0Bu8] => "Contacts:BodyTruncated",
    [1u8, 0x0Cu8] => "Contacts:Business2PhoneNumber",
    [1u8, 0x0Du8] => "Contacts:BusinessAddressCity",
    [1u8, 0x0Eu8] => "Contacts:BusinessAddressCountry",
    [1u8, 0x0Fu8] => "Contacts:BusinessAddressPostalCode",
    [1u8, 0x10u8] => "Contacts:BusinessAddressState",
    [1u8, 0x11u8] => "Contacts:BusinessAddressStreet",
    [1u8, 0x12u8] => "Contacts:BusinessFaxNumber",
    [1u8, 0x13u8] => "Contacts:BusinessPhoneNumber",
    [1u8, 0x14u8] => "Contacts:CarPhoneNumber",
    [1u8, 0x15u8] => "Contacts:Categories",
    [1u8, 0x16u8] => "Contacts:Category",
    [1u8, 0x17u8] => "Contacts:Children",
    [1u8, 0x18u8] => "Contacts:Child",
    [1u8, 0x19u8] => "Contacts:CompanyName",
    [1u8, 0x1Au8] => "Contacts:Department",
    [1u8, 0x1Bu8] => "Contacts:Email1Address",
    [1u8, 0x1Cu8] => "Contacts:Email2Address",
    [1u8, 0x1Du8] => "Contacts:Email3Address",
    [1u8, 0x1Eu8] => "Contacts:FileAs",
    [1u8, 0x1Fu8] => "Contacts:FirstName",
    [1u8, 0x20u8] => "Contacts:Home2PhoneNumber",
    [1u8, 0x21u8] => "Contacts:HomeAddressCity",
    [1u8, 0x22u8] => "Contacts:HomeAddressCountry",
    [1u8, 0x23u8] => "Contacts:HomeAddressPostalCode",
    [1u8, 0x24u8] => "Contacts:HomeAddressState",
    [1u8, 0x25u8] => "Contacts:HomeAddressStreet",
    [1u8, 0x26u8] => "Contacts:HomeFaxNumber",
    [1u8, 0x27u8] => "Contacts:HomePhoneNumber",
    [1u8, 0x28u8] => "Contacts:JobTitle",
    [1u8, 0x29u8] => "Contacts:LastName",
    [1u8, 0x2Au8] => "Contacts:MiddleName",
    [1u8, 0x2Bu8] => "Contacts:MobilePhoneNumber",
    [1u8, 0x2Cu8] => "Contacts:OfficeLocation",
    [1u8, 0x2Du8] => "Contacts:OtherAddressCity",
    [1u8, 0x2Eu8] => "Contacts:OtherAddressCountry",
    [1u8, 0x2Fu8] => "Contacts:OtherAddressPostalCode",
    [1u8, 0x30u8] => "Contacts:OtherAddressState",
    [1u8, 0x31u8] => "Contacts:OtherAddressStreet",
    [1u8, 0x32u8] => "Contacts:PagerNumber",
    [1u8, 0x33u8] => "Contacts:RadioPhoneNumber",
    [1u8, 0x34u8] => "Contacts:Spouse",
    [1u8, 0x35u8] => "Contacts:Suffix",
    [1u8, 0x36u8] => "Contacts:Title",
    [1u8, 0x37u8] => "Contacts:WebPage",
    [1u8, 0x38u8] => "Contacts:YomiCompanyName",
    [1u8, 0x39u8] => "Contacts:YomiFirstName",
    [1u8, 0x3Au8] => "Contacts:YomiLastName",
    [1u8, 0x3Cu8] => "Contacts:Picture",
    [1u8, 0x3Du8] => "Contacts:Alias",
    [1u8, 0x3Eu8] => "Contacts:WeightedRank",
    // Code page 2: Email ([MS-ASWBXML] v20250520 §2.1.2.1.3)
    [2u8, 0x05u8] => "Email:Attachment",
    [2u8, 0x06u8] => "Email:Attachments",
    [2u8, 0x07u8] => "Email:AttName",
    [2u8, 0x08u8] => "Email:AttSize",
    [2u8, 0x09u8] => "Email:Att0id",
    [2u8, 0x0Au8] => "Email:AttMethod",
    [2u8, 0x0Cu8] => "Email:Body",
    [2u8, 0x0Du8] => "Email:BodySize",
    [2u8, 0x0Eu8] => "Email:BodyTruncated",
    [2u8, 0x0Fu8] => "Email:DateReceived",
    [2u8, 0x10u8] => "Email:DisplayName",
    [2u8, 0x11u8] => "Email:DisplayTo",
    [2u8, 0x12u8] => "Email:Importance",
    [2u8, 0x13u8] => "Email:MessageClass",
    [2u8, 0x14u8] => "Email:Subject",
    [2u8, 0x15u8] => "Email:Read",
    [2u8, 0x16u8] => "Email:To",
    [2u8, 0x17u8] => "Email:Cc",
    [2u8, 0x18u8] => "Email:From",
    [2u8, 0x19u8] => "Email:ReplyTo",
    [2u8, 0x1Au8] => "Email:AllDayEvent",
    [2u8, 0x1Bu8] => "Email:Categories",
    [2u8, 0x1Cu8] => "Email:Category",
    [2u8, 0x1Du8] => "Email:DtStamp",
    [2u8, 0x1Eu8] => "Email:EndTime",
    [2u8, 0x1Fu8] => "Email:InstanceType",
    [2u8, 0x20u8] => "Email:BusyStatus",
    [2u8, 0x21u8] => "Email:Location",
    [2u8, 0x22u8] => "Email:MeetingRequest",
    [2u8, 0x23u8] => "Email:Organizer",
    [2u8, 0x24u8] => "Email:RecurrenceId",
    [2u8, 0x25u8] => "Email:Reminder",
    [2u8, 0x26u8] => "Email:ResponseRequested",
    [2u8, 0x27u8] => "Email:Recurrences",
    [2u8, 0x28u8] => "Email:Recurrence",
    [2u8, 0x29u8] => "Email:Type",
    [2u8, 0x2Au8] => "Email:Until",
    [2u8, 0x2Bu8] => "Email:Occurrences",
    [2u8, 0x2Cu8] => "Email:Interval",
    [2u8, 0x2Du8] => "Email:DayOfWeek",
    [2u8, 0x2Eu8] => "Email:DayOfMonth",
    [2u8, 0x2Fu8] => "Email:WeekOfMonth",
    [2u8, 0x30u8] => "Email:MonthOfYear",
    [2u8, 0x31u8] => "Email:StartTime",
    [2u8, 0x32u8] => "Email:Sensitivity",
    [2u8, 0x33u8] => "Email:TimeZone",
    [2u8, 0x34u8] => "Email:GlobalObjId",
    [2u8, 0x35u8] => "Email:ThreadTopic",
    [2u8, 0x36u8] => "Email:MIMEData",
    [2u8, 0x37u8] => "Email:MIMETruncated",
    [2u8, 0x38u8] => "Email:MIMESize",
    [2u8, 0x39u8] => "Email:InternetCPID",
    [2u8, 0x3Au8] => "Email:Flag",
    [2u8, 0x3Bu8] => "Email:Status",
    [2u8, 0x3Cu8] => "Email:ContentClass",
    [2u8, 0x3Du8] => "Email:FlagType",
    [2u8, 0x3Eu8] => "Email:CompleteTime",
    [2u8, 0x3Fu8] => "Email:DisallowNewTimeProposal",
    // Code page 4: Calendar ([MS-ASWBXML] v20250520 §2.1.2.1.4)
    [4u8, 0x05u8] => "Calendar:Timezone",
    [4u8, 0x06u8] => "Calendar:AllDayEvent",
    [4u8, 0x07u8] => "Calendar:Attendees",
    [4u8, 0x08u8] => "Calendar:Attendee",
    [4u8, 0x09u8] => "Calendar:Email",
    [4u8, 0x0Au8] => "Calendar:Name",
    [4u8, 0x0Bu8] => "Calendar:Body",
    [4u8, 0x0Cu8] => "Calendar:BodyTruncated",
    [4u8, 0x0Du8] => "Calendar:BusyStatus",
    [4u8, 0x0Eu8] => "Calendar:Categories",
    [4u8, 0x0Fu8] => "Calendar:Category",
    [4u8, 0x11u8] => "Calendar:DtStamp",
    [4u8, 0x12u8] => "Calendar:EndTime",
    [4u8, 0x13u8] => "Calendar:Exception",
    [4u8, 0x14u8] => "Calendar:Exceptions",
    [4u8, 0x15u8] => "Calendar:Deleted",
    [4u8, 0x16u8] => "Calendar:ExceptionStartTime",
    [4u8, 0x17u8] => "Calendar:Location",
    [4u8, 0x18u8] => "Calendar:MeetingStatus",
    [4u8, 0x19u8] => "Calendar:OrganizerEmail",
    [4u8, 0x1Au8] => "Calendar:OrganizerName",
    [4u8, 0x1Bu8] => "Calendar:Recurrence",
    [4u8, 0x1Cu8] => "Calendar:Type",
    [4u8, 0x1Du8] => "Calendar:Until",
    [4u8, 0x1Eu8] => "Calendar:Occurrences",
    [4u8, 0x1Fu8] => "Calendar:Interval",
    [4u8, 0x20u8] => "Calendar:DayOfWeek",
    [4u8, 0x21u8] => "Calendar:DayOfMonth",
    [4u8, 0x22u8] => "Calendar:WeekOfMonth",
    [4u8, 0x23u8] => "Calendar:MonthOfYear",
    [4u8, 0x24u8] => "Calendar:Reminder",
    [4u8, 0x25u8] => "Calendar:Sensitivity",
    [4u8, 0x26u8] => "Calendar:Subject",
    [4u8, 0x27u8] => "Calendar:StartTime",
    [4u8, 0x28u8] => "Calendar:UID",
    [4u8, 0x29u8] => "Calendar:AttendeeStatus",
    [4u8, 0x2Au8] => "Calendar:AttendeeType",
    [4u8, 0x33u8] => "Calendar:DisallowNewTimeProposal",
    [4u8, 0x34u8] => "Calendar:ResponseRequested",
    [4u8, 0x35u8] => "Calendar:AppointmentReplyTime",
    [4u8, 0x36u8] => "Calendar:ResponseType",
    [4u8, 0x37u8] => "Calendar:CalendarType",
    [4u8, 0x38u8] => "Calendar:IsLeapMonth",
    [4u8, 0x39u8] => "Calendar:FirstDayOfWeek",
    [4u8, 0x3Au8] => "Calendar:OnlineMeetingConfLink",
    [4u8, 0x3Bu8] => "Calendar:OnlineMeetingExternalLink",
    [4u8, 0x3Cu8] => "Calendar:ClientUid",
    // Code page 5: Move ([MS-ASWBXML] v20250520 §2.1.2.1.5)
    [5u8, 0x05u8] => "Move:MoveItems",
    [5u8, 0x06u8] => "Move:Move",
    [5u8, 0x07u8] => "Move:SrcMsgId",
    [5u8, 0x08u8] => "Move:SrcFldId",
    [5u8, 0x09u8] => "Move:DstFldId",
    [5u8, 0x0Au8] => "Move:Response",
    [5u8, 0x0Bu8] => "Move:Status",
    [5u8, 0x0Cu8] => "Move:DstMsgId",
    // Code page 6: GetItemEstimate ([MS-ASWBXML] v20250520 §2.1.2.1.6)
    [6u8, 0x05u8] => "GetItemEstimate:GetItemEstimate",
    [6u8, 0x07u8] => "GetItemEstimate:Collections",
    [6u8, 0x08u8] => "GetItemEstimate:Collection",
    [6u8, 0x09u8] => "GetItemEstimate:Class",
    [6u8, 0x0Au8] => "GetItemEstimate:CollectionId",
    [6u8, 0x0Cu8] => "GetItemEstimate:Estimate",
    [6u8, 0x0Du8] => "GetItemEstimate:Response",
    [6u8, 0x0Eu8] => "GetItemEstimate:Status",
    // Code page 7: FolderHierarchy ([MS-ASWBXML] v20250520 §2.1.2.1.7)
    [7u8, 0x05u8] => "FolderHierarchy:Folders",
    [7u8, 0x06u8] => "FolderHierarchy:Folder",
    [7u8, 0x07u8] => "FolderHierarchy:DisplayName",
    [7u8, 0x08u8] => "FolderHierarchy:ServerId",
    [7u8, 0x09u8] => "FolderHierarchy:ParentId",
    [7u8, 0x0Au8] => "FolderHierarchy:Type",
    [7u8, 0x0Cu8] => "FolderHierarchy:Status",
    [7u8, 0x0Eu8] => "FolderHierarchy:Changes",
    [7u8, 0x0Fu8] => "FolderHierarchy:Add",
    [7u8, 0x10u8] => "FolderHierarchy:Delete",
    [7u8, 0x11u8] => "FolderHierarchy:Update",
    [7u8, 0x12u8] => "FolderHierarchy:SyncKey",
    [7u8, 0x13u8] => "FolderHierarchy:FolderCreate",
    [7u8, 0x14u8] => "FolderHierarchy:FolderDelete",
    [7u8, 0x15u8] => "FolderHierarchy:FolderUpdate",
    [7u8, 0x16u8] => "FolderHierarchy:FolderSync",
    [7u8, 0x17u8] => "FolderHierarchy:Count",
    // Code page 8: MeetingResponse ([MS-ASWBXML] v20250520 §2.1.2.1.8)
    [8u8, 0x05u8] => "MeetingResponse:CalendarId",
    [8u8, 0x06u8] => "MeetingResponse:CollectionId",
    [8u8, 0x07u8] => "MeetingResponse:MeetingResponse",
    [8u8, 0x08u8] => "MeetingResponse:RequestId",
    [8u8, 0x09u8] => "MeetingResponse:Request",
    [8u8, 0x0Au8] => "MeetingResponse:Result",
    [8u8, 0x0Bu8] => "MeetingResponse:Status",
    [8u8, 0x0Cu8] => "MeetingResponse:UserResponse",
    [8u8, 0x0Eu8] => "MeetingResponse:InstanceId",
    [8u8, 0x10u8] => "MeetingResponse:ProposedStartTime",
    [8u8, 0x11u8] => "MeetingResponse:ProposedEndTime",
    [8u8, 0x12u8] => "MeetingResponse:SendResponse",
    // Code page 9: Tasks ([MS-ASWBXML] v20250520 §2.1.2.1.9)
    [9u8, 0x05u8] => "Tasks:Body",
    [9u8, 0x06u8] => "Tasks:BodySize",
    [9u8, 0x07u8] => "Tasks:BodyTruncated",
    [9u8, 0x08u8] => "Tasks:Categories",
    [9u8, 0x09u8] => "Tasks:Category",
    [9u8, 0x0Au8] => "Tasks:Complete",
    [9u8, 0x0Bu8] => "Tasks:DateCompleted",
    [9u8, 0x0Cu8] => "Tasks:DueDate",
    [9u8, 0x0Du8] => "Tasks:UtcDueDate",
    [9u8, 0x0Eu8] => "Tasks:Importance",
    [9u8, 0x0Fu8] => "Tasks:Recurrence",
    [9u8, 0x10u8] => "Tasks:Type",
    [9u8, 0x11u8] => "Tasks:Start",
    [9u8, 0x12u8] => "Tasks:Until",
    [9u8, 0x13u8] => "Tasks:Occurrences",
    [9u8, 0x14u8] => "Tasks:Interval",
    [9u8, 0x15u8] => "Tasks:DayOfMonth",
    [9u8, 0x16u8] => "Tasks:DayOfWeek",
    [9u8, 0x17u8] => "Tasks:WeekOfMonth",
    [9u8, 0x18u8] => "Tasks:MonthOfYear",
    [9u8, 0x19u8] => "Tasks:Regenerate",
    [9u8, 0x1Au8] => "Tasks:DeadOccur",
    [9u8, 0x1Bu8] => "Tasks:ReminderSet",
    [9u8, 0x1Cu8] => "Tasks:ReminderTime",
    [9u8, 0x1Du8] => "Tasks:Sensitivity",
    [9u8, 0x1Eu8] => "Tasks:StartDate",
    [9u8, 0x1Fu8] => "Tasks:UtcStartDate",
    [9u8, 0x20u8] => "Tasks:Subject",
    [9u8, 0x22u8] => "Tasks:OrdinalDate",
    [9u8, 0x23u8] => "Tasks:SubOrdinalDate",
    [9u8, 0x24u8] => "Tasks:CalendarType",
    [9u8, 0x25u8] => "Tasks:IsLeapMonth",
    [9u8, 0x26u8] => "Tasks:FirstDayOfWeek",
    // Code page 10: ResolveRecipients ([MS-ASWBXML] v20250520 §2.1.2.1.10)
    [10u8, 0x05u8] => "ResolveRecipients:ResolveRecipients",
    [10u8, 0x06u8] => "ResolveRecipients:Response",
    [10u8, 0x07u8] => "ResolveRecipients:Status",
    [10u8, 0x08u8] => "ResolveRecipients:Type",
    [10u8, 0x09u8] => "ResolveRecipients:Recipient",
    [10u8, 0x0Au8] => "ResolveRecipients:DisplayName",
    [10u8, 0x0Bu8] => "ResolveRecipients:EmailAddress",
    [10u8, 0x0Cu8] => "ResolveRecipients:Certificates",
    [10u8, 0x0Du8] => "ResolveRecipients:Certificate",
    [10u8, 0x0Eu8] => "ResolveRecipients:MiniCertificate",
    [10u8, 0x0Fu8] => "ResolveRecipients:Options",
    [10u8, 0x10u8] => "ResolveRecipients:To",
    [10u8, 0x11u8] => "ResolveRecipients:CertificateRetrieval",
    [10u8, 0x12u8] => "ResolveRecipients:RecipientCount",
    [10u8, 0x13u8] => "ResolveRecipients:MaxCertificates",
    [10u8, 0x14u8] => "ResolveRecipients:MaxAmbiguousRecipients",
    [10u8, 0x15u8] => "ResolveRecipients:CertificateCount",
    [10u8, 0x16u8] => "ResolveRecipients:Availability",
    [10u8, 0x17u8] => "ResolveRecipients:StartTime",
    [10u8, 0x18u8] => "ResolveRecipients:EndTime",
    [10u8, 0x19u8] => "ResolveRecipients:MergedFreeBusy",
    [10u8, 0x1Au8] => "ResolveRecipients:Picture",
    [10u8, 0x1Bu8] => "ResolveRecipients:MaxSize",
    [10u8, 0x1Cu8] => "ResolveRecipients:Data",
    [10u8, 0x1Du8] => "ResolveRecipients:MaxPictures",
    // Code page 11: ValidateCert ([MS-ASWBXML] v20250520 §2.1.2.1.11)
    [11u8, 0x05u8] => "ValidateCert:ValidateCert",
    [11u8, 0x06u8] => "ValidateCert:Certificates",
    [11u8, 0x07u8] => "ValidateCert:Certificate",
    [11u8, 0x08u8] => "ValidateCert:CertificateChain",
    [11u8, 0x09u8] => "ValidateCert:CheckCRL",
    [11u8, 0x0Au8] => "ValidateCert:Status",
    // Code page 12: Contacts2 ([MS-ASWBXML] v20250520 §2.1.2.1.12)
    [12u8, 0x05u8] => "Contacts2:CustomerId",
    [12u8, 0x06u8] => "Contacts2:GovernmentId",
    [12u8, 0x07u8] => "Contacts2:IMAddress",
    [12u8, 0x08u8] => "Contacts2:IMAddress2",
    [12u8, 0x09u8] => "Contacts2:IMAddress3",
    [12u8, 0x0Au8] => "Contacts2:ManagerName",
    [12u8, 0x0Bu8] => "Contacts2:CompanyMainPhone",
    [12u8, 0x0Cu8] => "Contacts2:AccountName",
    [12u8, 0x0Du8] => "Contacts2:NickName",
    [12u8, 0x0Eu8] => "Contacts2:MMS",
    // Code page 13: Ping ([MS-ASWBXML] v20250520 §2.1.2.1.13)
    [13u8, 0x05u8] => "Ping:Ping",
    [13u8, 0x07u8] => "Ping:Status",
    [13u8, 0x08u8] => "Ping:HeartbeatInterval",
    [13u8, 0x09u8] => "Ping:Folders",
    [13u8, 0x0Au8] => "Ping:Folder",
    [13u8, 0x0Bu8] => "Ping:Id",
    [13u8, 0x0Cu8] => "Ping:Class",
    [13u8, 0x0Du8] => "Ping:MaxFolders",
    // Code page 14: Provision ([MS-ASWBXML] v20250520 §2.1.2.1.14)
    [14u8, 0x05u8] => "Provision:Provision",
    [14u8, 0x06u8] => "Provision:Policies",
    [14u8, 0x07u8] => "Provision:Policy",
    [14u8, 0x08u8] => "Provision:PolicyType",
    [14u8, 0x09u8] => "Provision:PolicyKey",
    [14u8, 0x0Au8] => "Provision:Data",
    [14u8, 0x0Bu8] => "Provision:Status",
    [14u8, 0x0Cu8] => "Provision:RemoteWipe",
    [14u8, 0x0Du8] => "Provision:EASProvisionDoc",
    [14u8, 0x0Eu8] => "Provision:DevicePasswordEnabled",
    [14u8, 0x0Fu8] => "Provision:AlphanumericDevicePasswordRequired",
    [14u8, 0x10u8] => "Provision:RequireStorageCardEncryption",
    [14u8, 0x11u8] => "Provision:PasswordRecoveryEnabled",
    [14u8, 0x13u8] => "Provision:AttachmentsEnabled",
    [14u8, 0x14u8] => "Provision:MinDevicePasswordLength",
    [14u8, 0x15u8] => "Provision:MaxInactivityTimeDeviceLock",
    [14u8, 0x16u8] => "Provision:MaxDevicePasswordFailedAttempts",
    [14u8, 0x17u8] => "Provision:MaxAttachmentSize",
    [14u8, 0x18u8] => "Provision:AllowSimpleDevicePassword",
    [14u8, 0x19u8] => "Provision:DevicePasswordExpiration",
    [14u8, 0x1Au8] => "Provision:DevicePasswordHistory",
    [14u8, 0x1Bu8] => "Provision:AllowStorageCard",
    [14u8, 0x1Cu8] => "Provision:AllowCamera",
    [14u8, 0x1Du8] => "Provision:RequireDeviceEncryption",
    [14u8, 0x1Eu8] => "Provision:AllowUnsignedApplications",
    [14u8, 0x1Fu8] => "Provision:AllowUnsignedInstallationPackages",
    [14u8, 0x20u8] => "Provision:MinDevicePasswordComplexCharacters",
    [14u8, 0x21u8] => "Provision:AllowWiFi",
    [14u8, 0x22u8] => "Provision:AllowTextMessaging",
    [14u8, 0x23u8] => "Provision:AllowPOPIMAPEmail",
    [14u8, 0x24u8] => "Provision:AllowBluetooth",
    [14u8, 0x25u8] => "Provision:AllowIrDA",
    [14u8, 0x26u8] => "Provision:RequireManualSyncWhenRoaming",
    [14u8, 0x27u8] => "Provision:AllowDesktopSync",
    [14u8, 0x28u8] => "Provision:MaxCalendarAgeFilter",
    [14u8, 0x29u8] => "Provision:AllowHTMLEmail",
    [14u8, 0x2Au8] => "Provision:MaxEmailAgeFilter",
    [14u8, 0x2Bu8] => "Provision:MaxEmailBodyTruncationSize",
    [14u8, 0x2Cu8] => "Provision:MaxEmailHTMLBodyTruncationSize",
    [14u8, 0x2Du8] => "Provision:RequireSignedSMIMEMessages",
    [14u8, 0x2Eu8] => "Provision:RequireEncryptedSMIMEMessages",
    [14u8, 0x2Fu8] => "Provision:RequireSignedSMIMEAlgorithm",
    [14u8, 0x30u8] => "Provision:RequireEncryptionSMIMEAlgorithm",
    [14u8, 0x31u8] => "Provision:AllowSMIMEEncryptionAlgorithmNegotiation",
    [14u8, 0x32u8] => "Provision:AllowSMIMESoftCerts",
    [14u8, 0x33u8] => "Provision:AllowBrowser",
    [14u8, 0x34u8] => "Provision:AllowConsumerEmail",
    [14u8, 0x35u8] => "Provision:AllowRemoteDesktop",
    [14u8, 0x36u8] => "Provision:AllowInternetSharing",
    [14u8, 0x37u8] => "Provision:UnapprovedInROMApplicationList",
    [14u8, 0x38u8] => "Provision:ApplicationName",
    [14u8, 0x39u8] => "Provision:ApprovedApplicationList",
    [14u8, 0x3Au8] => "Provision:Hash",
    [14u8, 0x3Bu8] => "Provision:AccountOnlyRemoteWipe",
    // Code page 15: Search ([MS-ASWBXML] v20250520 §2.1.2.1.15)
    [15u8, 0x05u8] => "Search:Search",
    [15u8, 0x07u8] => "Search:Store",
    [15u8, 0x08u8] => "Search:Name",
    [15u8, 0x09u8] => "Search:Query",
    [15u8, 0x0Au8] => "Search:Options",
    [15u8, 0x0Bu8] => "Search:Range",
    [15u8, 0x0Cu8] => "Search:Status",
    [15u8, 0x0Du8] => "Search:Response",
    [15u8, 0x0Eu8] => "Search:Result",
    [15u8, 0x0Fu8] => "Search:Properties",
    [15u8, 0x10u8] => "Search:Total",
    [15u8, 0x11u8] => "Search:EqualTo",
    [15u8, 0x12u8] => "Search:Value",
    [15u8, 0x13u8] => "Search:And",
    [15u8, 0x14u8] => "Search:Or",
    [15u8, 0x15u8] => "Search:FreeText",
    [15u8, 0x17u8] => "Search:DeepTraversal",
    [15u8, 0x18u8] => "Search:LongId",
    [15u8, 0x19u8] => "Search:RebuildResults",
    [15u8, 0x1Au8] => "Search:LessThan",
    [15u8, 0x1Bu8] => "Search:GreaterThan",
    [15u8, 0x1Eu8] => "Search:UserName",
    [15u8, 0x1Fu8] => "Search:Password",
    [15u8, 0x20u8] => "Search:ConversationId",
    [15u8, 0x21u8] => "Search:Picture",
    [15u8, 0x22u8] => "Search:MaxSize",
    [15u8, 0x23u8] => "Search:MaxPictures",
    // Code page 16: GAL ([MS-ASWBXML] v20250520 §2.1.2.1.16)
    [16u8, 0x05u8] => "GAL:DisplayName",
    [16u8, 0x06u8] => "GAL:Phone",
    [16u8, 0x07u8] => "GAL:Office",
    [16u8, 0x08u8] => "GAL:Title",
    [16u8, 0x09u8] => "GAL:Company",
    [16u8, 0x0Au8] => "GAL:Alias",
    [16u8, 0x0Bu8] => "GAL:FirstName",
    [16u8, 0x0Cu8] => "GAL:LastName",
    [16u8, 0x0Du8] => "GAL:HomePhone",
    [16u8, 0x0Eu8] => "GAL:MobilePhone",
    [16u8, 0x0Fu8] => "GAL:EmailAddress",
    [16u8, 0x10u8] => "GAL:Picture",
    [16u8, 0x11u8] => "GAL:Status",
    [16u8, 0x12u8] => "GAL:Data",
    // Code page 17: AirSyncBase ([MS-ASWBXML] v20250520 §2.1.2.1.17)
    [17u8, 0x05u8] => "AirSyncBase:BodyPreference",
    [17u8, 0x06u8] => "AirSyncBase:Type",
    [17u8, 0x07u8] => "AirSyncBase:TruncationSize",
    [17u8, 0x08u8] => "AirSyncBase:AllOrNone",
    [17u8, 0x0Au8] => "AirSyncBase:Body",
    [17u8, 0x0Bu8] => "AirSyncBase:Data",
    [17u8, 0x0Cu8] => "AirSyncBase:EstimatedDataSize",
    [17u8, 0x0Du8] => "AirSyncBase:Truncated",
    [17u8, 0x0Eu8] => "AirSyncBase:Attachments",
    [17u8, 0x0Fu8] => "AirSyncBase:Attachment",
    [17u8, 0x10u8] => "AirSyncBase:DisplayName",
    [17u8, 0x11u8] => "AirSyncBase:FileReference",
    [17u8, 0x12u8] => "AirSyncBase:Method",
    [17u8, 0x13u8] => "AirSyncBase:ContentId",
    [17u8, 0x14u8] => "AirSyncBase:ContentLocation",
    [17u8, 0x15u8] => "AirSyncBase:IsInline",
    [17u8, 0x16u8] => "AirSyncBase:NativeBodyType",
    [17u8, 0x17u8] => "AirSyncBase:ContentType",
    [17u8, 0x18u8] => "AirSyncBase:Preview",
    [17u8, 0x19u8] => "AirSyncBase:BodyPartPreference",
    [17u8, 0x1Au8] => "AirSyncBase:BodyPart",
    [17u8, 0x1Bu8] => "AirSyncBase:Status",
    [17u8, 0x1Cu8] => "AirSyncBase:Add",
    [17u8, 0x1Du8] => "AirSyncBase:Delete",
    [17u8, 0x1Eu8] => "AirSyncBase:ClientId",
    [17u8, 0x1Fu8] => "AirSyncBase:Content",
    [17u8, 0x20u8] => "AirSyncBase:Location",
    [17u8, 0x21u8] => "AirSyncBase:Annotation",
    [17u8, 0x22u8] => "AirSyncBase:Street",
    [17u8, 0x23u8] => "AirSyncBase:City",
    [17u8, 0x24u8] => "AirSyncBase:State",
    [17u8, 0x25u8] => "AirSyncBase:Country",
    [17u8, 0x26u8] => "AirSyncBase:PostalCode",
    [17u8, 0x27u8] => "AirSyncBase:Latitude",
    [17u8, 0x28u8] => "AirSyncBase:Longitude",
    [17u8, 0x29u8] => "AirSyncBase:Accuracy",
    [17u8, 0x2Au8] => "AirSyncBase:Altitude",
    [17u8, 0x2Bu8] => "AirSyncBase:AltitudeAccuracy",
    [17u8, 0x2Cu8] => "AirSyncBase:LocationUri",
    [17u8, 0x2Du8] => "AirSyncBase:InstanceId",
    // Code page 18: Settings ([MS-ASWBXML] v20250520 §2.1.2.1.18)
    [18u8, 0x05u8] => "Settings:Settings",
    [18u8, 0x06u8] => "Settings:Status",
    [18u8, 0x07u8] => "Settings:Get",
    [18u8, 0x08u8] => "Settings:Set",
    [18u8, 0x09u8] => "Settings:Oof",
    [18u8, 0x0Au8] => "Settings:OofState",
    [18u8, 0x0Bu8] => "Settings:StartTime",
    [18u8, 0x0Cu8] => "Settings:EndTime",
    [18u8, 0x0Du8] => "Settings:OofMessage",
    [18u8, 0x0Eu8] => "Settings:AppliesToInternal",
    [18u8, 0x0Fu8] => "Settings:AppliesToExternalKnown",
    [18u8, 0x10u8] => "Settings:AppliesToExternalUnknown",
    [18u8, 0x11u8] => "Settings:Enabled",
    [18u8, 0x12u8] => "Settings:ReplyMessage",
    [18u8, 0x13u8] => "Settings:BodyType",
    [18u8, 0x14u8] => "Settings:DevicePassword",
    [18u8, 0x15u8] => "Settings:Password",
    [18u8, 0x16u8] => "Settings:DeviceInformation",
    [18u8, 0x17u8] => "Settings:Model",
    [18u8, 0x18u8] => "Settings:IMEI",
    [18u8, 0x19u8] => "Settings:FriendlyName",
    [18u8, 0x1Au8] => "Settings:OS",
    [18u8, 0x1Bu8] => "Settings:OSLanguage",
    [18u8, 0x1Cu8] => "Settings:PhoneNumber",
    [18u8, 0x1Du8] => "Settings:UserInformation",
    [18u8, 0x1Eu8] => "Settings:EmailAddresses",
    [18u8, 0x1Fu8] => "Settings:SMTPAddress",
    [18u8, 0x20u8] => "Settings:UserAgent",
    [18u8, 0x21u8] => "Settings:EnableOutboundSMS",
    [18u8, 0x22u8] => "Settings:MobileOperator",
    [18u8, 0x23u8] => "Settings:PrimarySmtpAddress",
    [18u8, 0x24u8] => "Settings:Accounts",
    [18u8, 0x25u8] => "Settings:Account",
    [18u8, 0x26u8] => "Settings:AccountId",
    [18u8, 0x27u8] => "Settings:AccountName",
    [18u8, 0x28u8] => "Settings:UserDisplayName",
    [18u8, 0x29u8] => "Settings:SendDisabled",
    [18u8, 0x2Bu8] => "Settings:RightsManagementInformation",
    // Code page 19: DocumentLibrary ([MS-ASWBXML] v20250520 §2.1.2.1.19)
    [19u8, 0x05u8] => "DocumentLibrary:LinkId",
    [19u8, 0x06u8] => "DocumentLibrary:DisplayName",
    [19u8, 0x07u8] => "DocumentLibrary:IsFolder",
    [19u8, 0x08u8] => "DocumentLibrary:CreationDate",
    [19u8, 0x09u8] => "DocumentLibrary:LastModifiedDate",
    [19u8, 0x0Au8] => "DocumentLibrary:IsHidden",
    [19u8, 0x0Bu8] => "DocumentLibrary:ContentLength",
    [19u8, 0x0Cu8] => "DocumentLibrary:ContentType",
    // Code page 20: ItemOperations ([MS-ASWBXML] v20250520 §2.1.2.1.20)
    [20u8, 0x05u8] => "ItemOperations:ItemOperations",
    [20u8, 0x06u8] => "ItemOperations:Fetch",
    [20u8, 0x07u8] => "ItemOperations:Store",
    [20u8, 0x08u8] => "ItemOperations:Options",
    [20u8, 0x09u8] => "ItemOperations:Range",
    [20u8, 0x0Au8] => "ItemOperations:Total",
    [20u8, 0x0Bu8] => "ItemOperations:Properties",
    [20u8, 0x0Cu8] => "ItemOperations:Data",
    [20u8, 0x0Du8] => "ItemOperations:Status",
    [20u8, 0x0Eu8] => "ItemOperations:Response",
    [20u8, 0x0Fu8] => "ItemOperations:Version",
    [20u8, 0x10u8] => "ItemOperations:Schema",
    [20u8, 0x11u8] => "ItemOperations:Part",
    [20u8, 0x12u8] => "ItemOperations:EmptyFolderContents",
    [20u8, 0x13u8] => "ItemOperations:DeleteSubFolders",
    [20u8, 0x14u8] => "ItemOperations:UserName",
    [20u8, 0x15u8] => "ItemOperations:Password",
    [20u8, 0x16u8] => "ItemOperations:Move",
    [20u8, 0x17u8] => "ItemOperations:DstFldId",
    [20u8, 0x18u8] => "ItemOperations:ConversationId",
    [20u8, 0x19u8] => "ItemOperations:MoveAlways",
    // Code page 21: ComposeMail ([MS-ASWBXML] v20250520 §2.1.2.1.21)
    [21u8, 0x05u8] => "ComposeMail:SendMail",
    [21u8, 0x06u8] => "ComposeMail:SmartForward",
    [21u8, 0x07u8] => "ComposeMail:SmartReply",
    [21u8, 0x08u8] => "ComposeMail:SaveInSentItems",
    [21u8, 0x09u8] => "ComposeMail:ReplaceMime",
    [21u8, 0x0Bu8] => "ComposeMail:Source",
    [21u8, 0x0Cu8] => "ComposeMail:FolderId",
    [21u8, 0x0Du8] => "ComposeMail:ItemId",
    [21u8, 0x0Eu8] => "ComposeMail:LongId",
    [21u8, 0x0Fu8] => "ComposeMail:InstanceId",
    [21u8, 0x10u8] => "ComposeMail:Mime",
    [21u8, 0x11u8] => "ComposeMail:ClientId",
    [21u8, 0x12u8] => "ComposeMail:Status",
    [21u8, 0x13u8] => "ComposeMail:AccountId",
    [21u8, 0x15u8] => "ComposeMail:Forwardees",
    [21u8, 0x16u8] => "ComposeMail:Forwardee",
    [21u8, 0x17u8] => "ComposeMail:Name",
    [21u8, 0x18u8] => "ComposeMail:Email",
    // Code page 22: Email2 ([MS-ASWBXML] v20250520 §2.1.2.1.22)
    [22u8, 0x05u8] => "Email2:UmCallerID",
    [22u8, 0x06u8] => "Email2:UmUserNotes",
    [22u8, 0x07u8] => "Email2:UmAttDuration",
    [22u8, 0x08u8] => "Email2:UmAttOrder",
    [22u8, 0x09u8] => "Email2:ConversationId",
    [22u8, 0x0Au8] => "Email2:ConversationIndex",
    [22u8, 0x0Bu8] => "Email2:LastVerbExecuted",
    [22u8, 0x0Cu8] => "Email2:LastVerbExecutionTime",
    [22u8, 0x0Du8] => "Email2:ReceivedAsBcc",
    [22u8, 0x0Eu8] => "Email2:Sender",
    [22u8, 0x0Fu8] => "Email2:CalendarType",
    [22u8, 0x10u8] => "Email2:IsLeapMonth",
    [22u8, 0x11u8] => "Email2:AccountId",
    [22u8, 0x12u8] => "Email2:FirstDayOfWeek",
    [22u8, 0x13u8] => "Email2:MeetingMessageType",
    [22u8, 0x15u8] => "Email2:IsDraft",
    [22u8, 0x16u8] => "Email2:Bcc",
    [22u8, 0x17u8] => "Email2:Send",
    // Code page 23: Notes ([MS-ASWBXML] v20250520 §2.1.2.1.23)
    [23u8, 0x05u8] => "Notes:Subject",
    [23u8, 0x06u8] => "Notes:MessageClass",
    [23u8, 0x07u8] => "Notes:LastModifiedDate",
    [23u8, 0x08u8] => "Notes:Categories",
    [23u8, 0x09u8] => "Notes:Category",
    // Code page 24: RightsManagement ([MS-ASWBXML] v20250520 §2.1.2.1.24)
    [24u8, 0x05u8] => "RightsManagement:RightsManagementSupport",
    [24u8, 0x06u8] => "RightsManagement:RightsManagementTemplates",
    [24u8, 0x07u8] => "RightsManagement:RightsManagementTemplate",
    [24u8, 0x08u8] => "RightsManagement:RightsManagementLicense",
    [24u8, 0x09u8] => "RightsManagement:EditAllowed",
    [24u8, 0x0Au8] => "RightsManagement:ReplyAllowed",
    [24u8, 0x0Bu8] => "RightsManagement:ReplyAllAllowed",
    [24u8, 0x0Cu8] => "RightsManagement:ForwardAllowed",
    [24u8, 0x0Du8] => "RightsManagement:ModifyRecipientsAllowed",
    [24u8, 0x0Eu8] => "RightsManagement:ExtractAllowed",
    [24u8, 0x0Fu8] => "RightsManagement:PrintAllowed",
    [24u8, 0x10u8] => "RightsManagement:ExportAllowed",
    [24u8, 0x11u8] => "RightsManagement:ProgrammaticAccessAllowed",
    [24u8, 0x12u8] => "RightsManagement:Owner",
    [24u8, 0x13u8] => "RightsManagement:ContentExpiryDate",
    [24u8, 0x14u8] => "RightsManagement:TemplateID",
    [24u8, 0x15u8] => "RightsManagement:TemplateName",
    [24u8, 0x16u8] => "RightsManagement:TemplateDescription",
    [24u8, 0x17u8] => "RightsManagement:ContentOwner",
    [24u8, 0x18u8] => "RightsManagement:RemoveRightsManagementProtection",
    // Code page 25: Find ([MS-ASWBXML] v20250520 §2.1.2.1.25)
    [25u8, 0x05u8] => "Find:Find",
    [25u8, 0x06u8] => "Find:SearchId",
    [25u8, 0x07u8] => "Find:ExecuteSearch",
    [25u8, 0x08u8] => "Find:MailBoxSearchCriterion",
    [25u8, 0x09u8] => "Find:Query",
    [25u8, 0x0Au8] => "Find:Status",
    [25u8, 0x0Bu8] => "Find:FreeText",
    [25u8, 0x0Cu8] => "Find:Options",
    [25u8, 0x0Du8] => "Find:Range",
    [25u8, 0x0Eu8] => "Find:DeepTraversal",
    [25u8, 0x11u8] => "Find:Response",
    [25u8, 0x12u8] => "Find:Result",
    [25u8, 0x13u8] => "Find:Properties",
    [25u8, 0x14u8] => "Find:Preview",
    [25u8, 0x15u8] => "Find:HasAttachments",
    [25u8, 0x16u8] => "Find:Total",
    [25u8, 0x17u8] => "Find:DisplayCc",
    [25u8, 0x18u8] => "Find:DisplayBcc",
    [25u8, 0x19u8] => "Find:GalSearchCriterion",
    [25u8, 0x20u8] => "Find:MaxPictures",
    [25u8, 0x21u8] => "Find:MaxSize",
    [25u8, 0x22u8] => "Find:Picture",
};

static NAME_TO_TAG: phf::Map<&'static str, [u8; 2]> = phf::phf_map! {
    "Sync" => [0u8, 0x05u8],
    "Responses" => [0u8, 0x06u8],
    "Add" => [0u8, 0x07u8],
    "Change" => [0u8, 0x08u8],
    "Delete" => [0u8, 0x09u8],
    "Fetch" => [0u8, 0x0Au8],
    "SyncKey" => [0u8, 0x0Bu8],
    "ClientId" => [0u8, 0x0Cu8],
    "ServerId" => [0u8, 0x0Du8],
    "Status" => [0u8, 0x0Eu8],
    "Collection" => [0u8, 0x0Fu8],
    "Class" => [0u8, 0x10u8],
    "CollectionId" => [0u8, 0x12u8],
    "GetChanges" => [0u8, 0x13u8],
    "MoreAvailable" => [0u8, 0x14u8],
    "WindowSize" => [0u8, 0x15u8],
    "Commands" => [0u8, 0x16u8],
    "Options" => [0u8, 0x17u8],
    "FilterType" => [0u8, 0x18u8],
    "Truncation" => [0u8, 0x19u8],
    "Conflict" => [0u8, 0x1Bu8],
    "Collections" => [0u8, 0x1Cu8],
    "ApplicationData" => [0u8, 0x1Du8],
    "DeletesAsMoves" => [0u8, 0x1Eu8],
    "Supported" => [0u8, 0x20u8],
    "SoftDelete" => [0u8, 0x21u8],
    "MIMESupport" => [0u8, 0x22u8],
    "MIMETruncation" => [0u8, 0x23u8],
    "Wait" => [0u8, 0x24u8],
    "Limit" => [0u8, 0x25u8],
    "Partial" => [0u8, 0x26u8],
    "ConversationMode" => [0u8, 0x27u8],
    "MaxItems" => [0u8, 0x28u8],
    "HeartbeatInterval" => [0u8, 0x29u8],
    "Contacts:Anniversary" => [1u8, 0x05u8],
    "Contacts:AssistantName" => [1u8, 0x06u8],
    "Contacts:AssistantPhoneNumber" => [1u8, 0x07u8],
    "Contacts:Birthday" => [1u8, 0x08u8],
    "Contacts:Body" => [1u8, 0x09u8],
    "Contacts:BodySize" => [1u8, 0x0Au8],
    "Contacts:BodyTruncated" => [1u8, 0x0Bu8],
    "Contacts:Business2PhoneNumber" => [1u8, 0x0Cu8],
    "Contacts:BusinessAddressCity" => [1u8, 0x0Du8],
    "Contacts:BusinessAddressCountry" => [1u8, 0x0Eu8],
    "Contacts:BusinessAddressPostalCode" => [1u8, 0x0Fu8],
    "Contacts:BusinessAddressState" => [1u8, 0x10u8],
    "Contacts:BusinessAddressStreet" => [1u8, 0x11u8],
    "Contacts:BusinessFaxNumber" => [1u8, 0x12u8],
    "Contacts:BusinessPhoneNumber" => [1u8, 0x13u8],
    "Contacts:CarPhoneNumber" => [1u8, 0x14u8],
    "Contacts:Categories" => [1u8, 0x15u8],
    "Contacts:Category" => [1u8, 0x16u8],
    "Contacts:Children" => [1u8, 0x17u8],
    "Contacts:Child" => [1u8, 0x18u8],
    "Contacts:CompanyName" => [1u8, 0x19u8],
    "Contacts:Department" => [1u8, 0x1Au8],
    "Contacts:Email1Address" => [1u8, 0x1Bu8],
    "Contacts:Email2Address" => [1u8, 0x1Cu8],
    "Contacts:Email3Address" => [1u8, 0x1Du8],
    "Contacts:FileAs" => [1u8, 0x1Eu8],
    "Contacts:FirstName" => [1u8, 0x1Fu8],
    "Contacts:Home2PhoneNumber" => [1u8, 0x20u8],
    "Contacts:HomeAddressCity" => [1u8, 0x21u8],
    "Contacts:HomeAddressCountry" => [1u8, 0x22u8],
    "Contacts:HomeAddressPostalCode" => [1u8, 0x23u8],
    "Contacts:HomeAddressState" => [1u8, 0x24u8],
    "Contacts:HomeAddressStreet" => [1u8, 0x25u8],
    "Contacts:HomeFaxNumber" => [1u8, 0x26u8],
    "Contacts:HomePhoneNumber" => [1u8, 0x27u8],
    "Contacts:JobTitle" => [1u8, 0x28u8],
    "Contacts:LastName" => [1u8, 0x29u8],
    "Contacts:MiddleName" => [1u8, 0x2Au8],
    "Contacts:MobilePhoneNumber" => [1u8, 0x2Bu8],
    "Contacts:OfficeLocation" => [1u8, 0x2Cu8],
    "Contacts:OtherAddressCity" => [1u8, 0x2Du8],
    "Contacts:OtherAddressCountry" => [1u8, 0x2Eu8],
    "Contacts:OtherAddressPostalCode" => [1u8, 0x2Fu8],
    "Contacts:OtherAddressState" => [1u8, 0x30u8],
    "Contacts:OtherAddressStreet" => [1u8, 0x31u8],
    "Contacts:PagerNumber" => [1u8, 0x32u8],
    "Contacts:RadioPhoneNumber" => [1u8, 0x33u8],
    "Contacts:Spouse" => [1u8, 0x34u8],
    "Contacts:Suffix" => [1u8, 0x35u8],
    "Contacts:Title" => [1u8, 0x36u8],
    "Contacts:WebPage" => [1u8, 0x37u8],
    "Contacts:YomiCompanyName" => [1u8, 0x38u8],
    "Contacts:YomiFirstName" => [1u8, 0x39u8],
    "Contacts:YomiLastName" => [1u8, 0x3Au8],
    "Contacts:Picture" => [1u8, 0x3Cu8],
    "Contacts:Alias" => [1u8, 0x3Du8],
    "Contacts:WeightedRank" => [1u8, 0x3Eu8],
    "Email:Attachment" => [2u8, 0x05u8],
    "Email:Attachments" => [2u8, 0x06u8],
    "Email:AttName" => [2u8, 0x07u8],
    "Email:AttSize" => [2u8, 0x08u8],
    "Email:Att0id" => [2u8, 0x09u8],
    "Email:AttMethod" => [2u8, 0x0Au8],
    "Email:Body" => [2u8, 0x0Cu8],
    "Email:BodySize" => [2u8, 0x0Du8],
    "Email:BodyTruncated" => [2u8, 0x0Eu8],
    "Email:DateReceived" => [2u8, 0x0Fu8],
    "Email:DisplayName" => [2u8, 0x10u8],
    "Email:DisplayTo" => [2u8, 0x11u8],
    "Email:Importance" => [2u8, 0x12u8],
    "Email:MessageClass" => [2u8, 0x13u8],
    "Email:Subject" => [2u8, 0x14u8],
    "Email:Read" => [2u8, 0x15u8],
    "Email:To" => [2u8, 0x16u8],
    "Email:Cc" => [2u8, 0x17u8],
    "Email:From" => [2u8, 0x18u8],
    "Email:ReplyTo" => [2u8, 0x19u8],
    "Email:AllDayEvent" => [2u8, 0x1Au8],
    "Email:Categories" => [2u8, 0x1Bu8],
    "Email:Category" => [2u8, 0x1Cu8],
    "Email:DtStamp" => [2u8, 0x1Du8],
    "Email:EndTime" => [2u8, 0x1Eu8],
    "Email:InstanceType" => [2u8, 0x1Fu8],
    "Email:BusyStatus" => [2u8, 0x20u8],
    "Email:Location" => [2u8, 0x21u8],
    "Email:MeetingRequest" => [2u8, 0x22u8],
    "Email:Organizer" => [2u8, 0x23u8],
    "Email:RecurrenceId" => [2u8, 0x24u8],
    "Email:Reminder" => [2u8, 0x25u8],
    "Email:ResponseRequested" => [2u8, 0x26u8],
    "Email:Recurrences" => [2u8, 0x27u8],
    "Email:Recurrence" => [2u8, 0x28u8],
    "Email:Type" => [2u8, 0x29u8],
    "Email:Until" => [2u8, 0x2Au8],
    "Email:Occurrences" => [2u8, 0x2Bu8],
    "Email:Interval" => [2u8, 0x2Cu8],
    "Email:DayOfWeek" => [2u8, 0x2Du8],
    "Email:DayOfMonth" => [2u8, 0x2Eu8],
    "Email:WeekOfMonth" => [2u8, 0x2Fu8],
    "Email:MonthOfYear" => [2u8, 0x30u8],
    "Email:StartTime" => [2u8, 0x31u8],
    "Email:Sensitivity" => [2u8, 0x32u8],
    "Email:TimeZone" => [2u8, 0x33u8],
    "Email:GlobalObjId" => [2u8, 0x34u8],
    "Email:ThreadTopic" => [2u8, 0x35u8],
    "Email:MIMEData" => [2u8, 0x36u8],
    "Email:MIMETruncated" => [2u8, 0x37u8],
    "Email:MIMESize" => [2u8, 0x38u8],
    "Email:InternetCPID" => [2u8, 0x39u8],
    "Email:Flag" => [2u8, 0x3Au8],
    "Email:Status" => [2u8, 0x3Bu8],
    "Email:ContentClass" => [2u8, 0x3Cu8],
    "Email:FlagType" => [2u8, 0x3Du8],
    "Email:CompleteTime" => [2u8, 0x3Eu8],
    "Email:DisallowNewTimeProposal" => [2u8, 0x3Fu8],
    "Calendar:Timezone" => [4u8, 0x05u8],
    "Calendar:AllDayEvent" => [4u8, 0x06u8],
    "Calendar:Attendees" => [4u8, 0x07u8],
    "Calendar:Attendee" => [4u8, 0x08u8],
    "Calendar:Email" => [4u8, 0x09u8],
    "Calendar:Name" => [4u8, 0x0Au8],
    "Calendar:Body" => [4u8, 0x0Bu8],
    "Calendar:BodyTruncated" => [4u8, 0x0Cu8],
    "Calendar:BusyStatus" => [4u8, 0x0Du8],
    "Calendar:Categories" => [4u8, 0x0Eu8],
    "Calendar:Category" => [4u8, 0x0Fu8],
    "Calendar:DtStamp" => [4u8, 0x11u8],
    "Calendar:EndTime" => [4u8, 0x12u8],
    "Calendar:Exception" => [4u8, 0x13u8],
    "Calendar:Exceptions" => [4u8, 0x14u8],
    "Calendar:Deleted" => [4u8, 0x15u8],
    "Calendar:ExceptionStartTime" => [4u8, 0x16u8],
    "Calendar:Location" => [4u8, 0x17u8],
    "Calendar:MeetingStatus" => [4u8, 0x18u8],
    "Calendar:OrganizerEmail" => [4u8, 0x19u8],
    "Calendar:OrganizerName" => [4u8, 0x1Au8],
    "Calendar:Recurrence" => [4u8, 0x1Bu8],
    "Calendar:Type" => [4u8, 0x1Cu8],
    "Calendar:Until" => [4u8, 0x1Du8],
    "Calendar:Occurrences" => [4u8, 0x1Eu8],
    "Calendar:Interval" => [4u8, 0x1Fu8],
    "Calendar:DayOfWeek" => [4u8, 0x20u8],
    "Calendar:DayOfMonth" => [4u8, 0x21u8],
    "Calendar:WeekOfMonth" => [4u8, 0x22u8],
    "Calendar:MonthOfYear" => [4u8, 0x23u8],
    "Calendar:Reminder" => [4u8, 0x24u8],
    "Calendar:Sensitivity" => [4u8, 0x25u8],
    "Calendar:Subject" => [4u8, 0x26u8],
    "Calendar:StartTime" => [4u8, 0x27u8],
    "Calendar:UID" => [4u8, 0x28u8],
    "Calendar:AttendeeStatus" => [4u8, 0x29u8],
    "Calendar:AttendeeType" => [4u8, 0x2Au8],
    "Calendar:DisallowNewTimeProposal" => [4u8, 0x33u8],
    "Calendar:ResponseRequested" => [4u8, 0x34u8],
    "Calendar:AppointmentReplyTime" => [4u8, 0x35u8],
    "Calendar:ResponseType" => [4u8, 0x36u8],
    "Calendar:CalendarType" => [4u8, 0x37u8],
    "Calendar:IsLeapMonth" => [4u8, 0x38u8],
    "Calendar:FirstDayOfWeek" => [4u8, 0x39u8],
    "Calendar:OnlineMeetingConfLink" => [4u8, 0x3Au8],
    "Calendar:OnlineMeetingExternalLink" => [4u8, 0x3Bu8],
    "Calendar:ClientUid" => [4u8, 0x3Cu8],
    "Move:MoveItems" => [5u8, 0x05u8],
    "Move:Move" => [5u8, 0x06u8],
    "Move:SrcMsgId" => [5u8, 0x07u8],
    "Move:SrcFldId" => [5u8, 0x08u8],
    "Move:DstFldId" => [5u8, 0x09u8],
    "Move:Response" => [5u8, 0x0Au8],
    "Move:Status" => [5u8, 0x0Bu8],
    "Move:DstMsgId" => [5u8, 0x0Cu8],
    "GetItemEstimate:GetItemEstimate" => [6u8, 0x05u8],
    "GetItemEstimate:Collections" => [6u8, 0x07u8],
    "GetItemEstimate:Collection" => [6u8, 0x08u8],
    "GetItemEstimate:Class" => [6u8, 0x09u8],
    "GetItemEstimate:CollectionId" => [6u8, 0x0Au8],
    "GetItemEstimate:Estimate" => [6u8, 0x0Cu8],
    "GetItemEstimate:Response" => [6u8, 0x0Du8],
    "GetItemEstimate:Status" => [6u8, 0x0Eu8],
    "FolderHierarchy:Folders" => [7u8, 0x05u8],
    "FolderHierarchy:Folder" => [7u8, 0x06u8],
    "FolderHierarchy:DisplayName" => [7u8, 0x07u8],
    "FolderHierarchy:ServerId" => [7u8, 0x08u8],
    "FolderHierarchy:ParentId" => [7u8, 0x09u8],
    "FolderHierarchy:Type" => [7u8, 0x0Au8],
    "FolderHierarchy:Status" => [7u8, 0x0Cu8],
    "FolderHierarchy:Changes" => [7u8, 0x0Eu8],
    "FolderHierarchy:Add" => [7u8, 0x0Fu8],
    "FolderHierarchy:Delete" => [7u8, 0x10u8],
    "FolderHierarchy:Update" => [7u8, 0x11u8],
    "FolderHierarchy:SyncKey" => [7u8, 0x12u8],
    "FolderHierarchy:FolderCreate" => [7u8, 0x13u8],
    "FolderHierarchy:FolderDelete" => [7u8, 0x14u8],
    "FolderHierarchy:FolderUpdate" => [7u8, 0x15u8],
    "FolderHierarchy:FolderSync" => [7u8, 0x16u8],
    "FolderHierarchy:Count" => [7u8, 0x17u8],
    "MeetingResponse:CalendarId" => [8u8, 0x05u8],
    "MeetingResponse:CollectionId" => [8u8, 0x06u8],
    "MeetingResponse:MeetingResponse" => [8u8, 0x07u8],
    "MeetingResponse:RequestId" => [8u8, 0x08u8],
    "MeetingResponse:Request" => [8u8, 0x09u8],
    "MeetingResponse:Result" => [8u8, 0x0Au8],
    "MeetingResponse:Status" => [8u8, 0x0Bu8],
    "MeetingResponse:UserResponse" => [8u8, 0x0Cu8],
    "MeetingResponse:InstanceId" => [8u8, 0x0Eu8],
    "MeetingResponse:ProposedStartTime" => [8u8, 0x10u8],
    "MeetingResponse:ProposedEndTime" => [8u8, 0x11u8],
    "MeetingResponse:SendResponse" => [8u8, 0x12u8],
    "Tasks:Body" => [9u8, 0x05u8],
    "Tasks:BodySize" => [9u8, 0x06u8],
    "Tasks:BodyTruncated" => [9u8, 0x07u8],
    "Tasks:Categories" => [9u8, 0x08u8],
    "Tasks:Category" => [9u8, 0x09u8],
    "Tasks:Complete" => [9u8, 0x0Au8],
    "Tasks:DateCompleted" => [9u8, 0x0Bu8],
    "Tasks:DueDate" => [9u8, 0x0Cu8],
    "Tasks:UtcDueDate" => [9u8, 0x0Du8],
    "Tasks:Importance" => [9u8, 0x0Eu8],
    "Tasks:Recurrence" => [9u8, 0x0Fu8],
    "Tasks:Type" => [9u8, 0x10u8],
    "Tasks:Start" => [9u8, 0x11u8],
    "Tasks:Until" => [9u8, 0x12u8],
    "Tasks:Occurrences" => [9u8, 0x13u8],
    "Tasks:Interval" => [9u8, 0x14u8],
    "Tasks:DayOfMonth" => [9u8, 0x15u8],
    "Tasks:DayOfWeek" => [9u8, 0x16u8],
    "Tasks:WeekOfMonth" => [9u8, 0x17u8],
    "Tasks:MonthOfYear" => [9u8, 0x18u8],
    "Tasks:Regenerate" => [9u8, 0x19u8],
    "Tasks:DeadOccur" => [9u8, 0x1Au8],
    "Tasks:ReminderSet" => [9u8, 0x1Bu8],
    "Tasks:ReminderTime" => [9u8, 0x1Cu8],
    "Tasks:Sensitivity" => [9u8, 0x1Du8],
    "Tasks:StartDate" => [9u8, 0x1Eu8],
    "Tasks:UtcStartDate" => [9u8, 0x1Fu8],
    "Tasks:Subject" => [9u8, 0x20u8],
    "Tasks:OrdinalDate" => [9u8, 0x22u8],
    "Tasks:SubOrdinalDate" => [9u8, 0x23u8],
    "Tasks:CalendarType" => [9u8, 0x24u8],
    "Tasks:IsLeapMonth" => [9u8, 0x25u8],
    "Tasks:FirstDayOfWeek" => [9u8, 0x26u8],
    "ResolveRecipients:ResolveRecipients" => [10u8, 0x05u8],
    "ResolveRecipients:Response" => [10u8, 0x06u8],
    "ResolveRecipients:Status" => [10u8, 0x07u8],
    "ResolveRecipients:Type" => [10u8, 0x08u8],
    "ResolveRecipients:Recipient" => [10u8, 0x09u8],
    "ResolveRecipients:DisplayName" => [10u8, 0x0Au8],
    "ResolveRecipients:EmailAddress" => [10u8, 0x0Bu8],
    "ResolveRecipients:Certificates" => [10u8, 0x0Cu8],
    "ResolveRecipients:Certificate" => [10u8, 0x0Du8],
    "ResolveRecipients:MiniCertificate" => [10u8, 0x0Eu8],
    "ResolveRecipients:Options" => [10u8, 0x0Fu8],
    "ResolveRecipients:To" => [10u8, 0x10u8],
    "ResolveRecipients:CertificateRetrieval" => [10u8, 0x11u8],
    "ResolveRecipients:RecipientCount" => [10u8, 0x12u8],
    "ResolveRecipients:MaxCertificates" => [10u8, 0x13u8],
    "ResolveRecipients:MaxAmbiguousRecipients" => [10u8, 0x14u8],
    "ResolveRecipients:CertificateCount" => [10u8, 0x15u8],
    "ResolveRecipients:Availability" => [10u8, 0x16u8],
    "ResolveRecipients:StartTime" => [10u8, 0x17u8],
    "ResolveRecipients:EndTime" => [10u8, 0x18u8],
    "ResolveRecipients:MergedFreeBusy" => [10u8, 0x19u8],
    "ResolveRecipients:Picture" => [10u8, 0x1Au8],
    "ResolveRecipients:MaxSize" => [10u8, 0x1Bu8],
    "ResolveRecipients:Data" => [10u8, 0x1Cu8],
    "ResolveRecipients:MaxPictures" => [10u8, 0x1Du8],
    "ValidateCert:ValidateCert" => [11u8, 0x05u8],
    "ValidateCert:Certificates" => [11u8, 0x06u8],
    "ValidateCert:Certificate" => [11u8, 0x07u8],
    "ValidateCert:CertificateChain" => [11u8, 0x08u8],
    "ValidateCert:CheckCRL" => [11u8, 0x09u8],
    "ValidateCert:Status" => [11u8, 0x0Au8],
    "Contacts2:CustomerId" => [12u8, 0x05u8],
    "Contacts2:GovernmentId" => [12u8, 0x06u8],
    "Contacts2:IMAddress" => [12u8, 0x07u8],
    "Contacts2:IMAddress2" => [12u8, 0x08u8],
    "Contacts2:IMAddress3" => [12u8, 0x09u8],
    "Contacts2:ManagerName" => [12u8, 0x0Au8],
    "Contacts2:CompanyMainPhone" => [12u8, 0x0Bu8],
    "Contacts2:AccountName" => [12u8, 0x0Cu8],
    "Contacts2:NickName" => [12u8, 0x0Du8],
    "Contacts2:MMS" => [12u8, 0x0Eu8],
    "Ping:Ping" => [13u8, 0x05u8],
    "Ping:Status" => [13u8, 0x07u8],
    "Ping:HeartbeatInterval" => [13u8, 0x08u8],
    "Ping:Folders" => [13u8, 0x09u8],
    "Ping:Folder" => [13u8, 0x0Au8],
    "Ping:Id" => [13u8, 0x0Bu8],
    "Ping:Class" => [13u8, 0x0Cu8],
    "Ping:MaxFolders" => [13u8, 0x0Du8],
    "Provision:Provision" => [14u8, 0x05u8],
    "Provision:Policies" => [14u8, 0x06u8],
    "Provision:Policy" => [14u8, 0x07u8],
    "Provision:PolicyType" => [14u8, 0x08u8],
    "Provision:PolicyKey" => [14u8, 0x09u8],
    "Provision:Data" => [14u8, 0x0Au8],
    "Provision:Status" => [14u8, 0x0Bu8],
    "Provision:RemoteWipe" => [14u8, 0x0Cu8],
    "Provision:EASProvisionDoc" => [14u8, 0x0Du8],
    "Provision:DevicePasswordEnabled" => [14u8, 0x0Eu8],
    "Provision:AlphanumericDevicePasswordRequired" => [14u8, 0x0Fu8],
    "Provision:RequireStorageCardEncryption" => [14u8, 0x10u8],
    "Provision:PasswordRecoveryEnabled" => [14u8, 0x11u8],
    "Provision:AttachmentsEnabled" => [14u8, 0x13u8],
    "Provision:MinDevicePasswordLength" => [14u8, 0x14u8],
    "Provision:MaxInactivityTimeDeviceLock" => [14u8, 0x15u8],
    "Provision:MaxDevicePasswordFailedAttempts" => [14u8, 0x16u8],
    "Provision:MaxAttachmentSize" => [14u8, 0x17u8],
    "Provision:AllowSimpleDevicePassword" => [14u8, 0x18u8],
    "Provision:DevicePasswordExpiration" => [14u8, 0x19u8],
    "Provision:DevicePasswordHistory" => [14u8, 0x1Au8],
    "Provision:AllowStorageCard" => [14u8, 0x1Bu8],
    "Provision:AllowCamera" => [14u8, 0x1Cu8],
    "Provision:RequireDeviceEncryption" => [14u8, 0x1Du8],
    "Provision:AllowUnsignedApplications" => [14u8, 0x1Eu8],
    "Provision:AllowUnsignedInstallationPackages" => [14u8, 0x1Fu8],
    "Provision:MinDevicePasswordComplexCharacters" => [14u8, 0x20u8],
    "Provision:AllowWiFi" => [14u8, 0x21u8],
    "Provision:AllowTextMessaging" => [14u8, 0x22u8],
    "Provision:AllowPOPIMAPEmail" => [14u8, 0x23u8],
    "Provision:AllowBluetooth" => [14u8, 0x24u8],
    "Provision:AllowIrDA" => [14u8, 0x25u8],
    "Provision:RequireManualSyncWhenRoaming" => [14u8, 0x26u8],
    "Provision:AllowDesktopSync" => [14u8, 0x27u8],
    "Provision:MaxCalendarAgeFilter" => [14u8, 0x28u8],
    "Provision:AllowHTMLEmail" => [14u8, 0x29u8],
    "Provision:MaxEmailAgeFilter" => [14u8, 0x2Au8],
    "Provision:MaxEmailBodyTruncationSize" => [14u8, 0x2Bu8],
    "Provision:MaxEmailHTMLBodyTruncationSize" => [14u8, 0x2Cu8],
    "Provision:RequireSignedSMIMEMessages" => [14u8, 0x2Du8],
    "Provision:RequireEncryptedSMIMEMessages" => [14u8, 0x2Eu8],
    "Provision:RequireSignedSMIMEAlgorithm" => [14u8, 0x2Fu8],
    "Provision:RequireEncryptionSMIMEAlgorithm" => [14u8, 0x30u8],
    "Provision:AllowSMIMEEncryptionAlgorithmNegotiation" => [14u8, 0x31u8],
    "Provision:AllowSMIMESoftCerts" => [14u8, 0x32u8],
    "Provision:AllowBrowser" => [14u8, 0x33u8],
    "Provision:AllowConsumerEmail" => [14u8, 0x34u8],
    "Provision:AllowRemoteDesktop" => [14u8, 0x35u8],
    "Provision:AllowInternetSharing" => [14u8, 0x36u8],
    "Provision:UnapprovedInROMApplicationList" => [14u8, 0x37u8],
    "Provision:ApplicationName" => [14u8, 0x38u8],
    "Provision:ApprovedApplicationList" => [14u8, 0x39u8],
    "Provision:Hash" => [14u8, 0x3Au8],
    "Provision:AccountOnlyRemoteWipe" => [14u8, 0x3Bu8],
    "Search:Search" => [15u8, 0x05u8],
    "Search:Store" => [15u8, 0x07u8],
    "Search:Name" => [15u8, 0x08u8],
    "Search:Query" => [15u8, 0x09u8],
    "Search:Options" => [15u8, 0x0Au8],
    "Search:Range" => [15u8, 0x0Bu8],
    "Search:Status" => [15u8, 0x0Cu8],
    "Search:Response" => [15u8, 0x0Du8],
    "Search:Result" => [15u8, 0x0Eu8],
    "Search:Properties" => [15u8, 0x0Fu8],
    "Search:Total" => [15u8, 0x10u8],
    "Search:EqualTo" => [15u8, 0x11u8],
    "Search:Value" => [15u8, 0x12u8],
    "Search:And" => [15u8, 0x13u8],
    "Search:Or" => [15u8, 0x14u8],
    "Search:FreeText" => [15u8, 0x15u8],
    "Search:DeepTraversal" => [15u8, 0x17u8],
    "Search:LongId" => [15u8, 0x18u8],
    "Search:RebuildResults" => [15u8, 0x19u8],
    "Search:LessThan" => [15u8, 0x1Au8],
    "Search:GreaterThan" => [15u8, 0x1Bu8],
    "Search:UserName" => [15u8, 0x1Eu8],
    "Search:Password" => [15u8, 0x1Fu8],
    "Search:ConversationId" => [15u8, 0x20u8],
    "Search:Picture" => [15u8, 0x21u8],
    "Search:MaxSize" => [15u8, 0x22u8],
    "Search:MaxPictures" => [15u8, 0x23u8],
    "GAL:DisplayName" => [16u8, 0x05u8],
    "GAL:Phone" => [16u8, 0x06u8],
    "GAL:Office" => [16u8, 0x07u8],
    "GAL:Title" => [16u8, 0x08u8],
    "GAL:Company" => [16u8, 0x09u8],
    "GAL:Alias" => [16u8, 0x0Au8],
    "GAL:FirstName" => [16u8, 0x0Bu8],
    "GAL:LastName" => [16u8, 0x0Cu8],
    "GAL:HomePhone" => [16u8, 0x0Du8],
    "GAL:MobilePhone" => [16u8, 0x0Eu8],
    "GAL:EmailAddress" => [16u8, 0x0Fu8],
    "GAL:Picture" => [16u8, 0x10u8],
    "GAL:Status" => [16u8, 0x11u8],
    "GAL:Data" => [16u8, 0x12u8],
    "AirSyncBase:BodyPreference" => [17u8, 0x05u8],
    "AirSyncBase:Type" => [17u8, 0x06u8],
    "AirSyncBase:TruncationSize" => [17u8, 0x07u8],
    "AirSyncBase:AllOrNone" => [17u8, 0x08u8],
    "AirSyncBase:Body" => [17u8, 0x0Au8],
    "AirSyncBase:Data" => [17u8, 0x0Bu8],
    "AirSyncBase:EstimatedDataSize" => [17u8, 0x0Cu8],
    "AirSyncBase:Truncated" => [17u8, 0x0Du8],
    "AirSyncBase:Attachments" => [17u8, 0x0Eu8],
    "AirSyncBase:Attachment" => [17u8, 0x0Fu8],
    "AirSyncBase:DisplayName" => [17u8, 0x10u8],
    "AirSyncBase:FileReference" => [17u8, 0x11u8],
    "AirSyncBase:Method" => [17u8, 0x12u8],
    "AirSyncBase:ContentId" => [17u8, 0x13u8],
    "AirSyncBase:ContentLocation" => [17u8, 0x14u8],
    "AirSyncBase:IsInline" => [17u8, 0x15u8],
    "AirSyncBase:NativeBodyType" => [17u8, 0x16u8],
    "AirSyncBase:ContentType" => [17u8, 0x17u8],
    "AirSyncBase:Preview" => [17u8, 0x18u8],
    "AirSyncBase:BodyPartPreference" => [17u8, 0x19u8],
    "AirSyncBase:BodyPart" => [17u8, 0x1Au8],
    "AirSyncBase:Status" => [17u8, 0x1Bu8],
    "AirSyncBase:Add" => [17u8, 0x1Cu8],
    "AirSyncBase:Delete" => [17u8, 0x1Du8],
    "AirSyncBase:ClientId" => [17u8, 0x1Eu8],
    "AirSyncBase:Content" => [17u8, 0x1Fu8],
    "AirSyncBase:Location" => [17u8, 0x20u8],
    "AirSyncBase:Annotation" => [17u8, 0x21u8],
    "AirSyncBase:Street" => [17u8, 0x22u8],
    "AirSyncBase:City" => [17u8, 0x23u8],
    "AirSyncBase:State" => [17u8, 0x24u8],
    "AirSyncBase:Country" => [17u8, 0x25u8],
    "AirSyncBase:PostalCode" => [17u8, 0x26u8],
    "AirSyncBase:Latitude" => [17u8, 0x27u8],
    "AirSyncBase:Longitude" => [17u8, 0x28u8],
    "AirSyncBase:Accuracy" => [17u8, 0x29u8],
    "AirSyncBase:Altitude" => [17u8, 0x2Au8],
    "AirSyncBase:AltitudeAccuracy" => [17u8, 0x2Bu8],
    "AirSyncBase:LocationUri" => [17u8, 0x2Cu8],
    "AirSyncBase:InstanceId" => [17u8, 0x2Du8],
    "Settings:Settings" => [18u8, 0x05u8],
    "Settings:Status" => [18u8, 0x06u8],
    "Settings:Get" => [18u8, 0x07u8],
    "Settings:Set" => [18u8, 0x08u8],
    "Settings:Oof" => [18u8, 0x09u8],
    "Settings:OofState" => [18u8, 0x0Au8],
    "Settings:StartTime" => [18u8, 0x0Bu8],
    "Settings:EndTime" => [18u8, 0x0Cu8],
    "Settings:OofMessage" => [18u8, 0x0Du8],
    "Settings:AppliesToInternal" => [18u8, 0x0Eu8],
    "Settings:AppliesToExternalKnown" => [18u8, 0x0Fu8],
    "Settings:AppliesToExternalUnknown" => [18u8, 0x10u8],
    "Settings:Enabled" => [18u8, 0x11u8],
    "Settings:ReplyMessage" => [18u8, 0x12u8],
    "Settings:BodyType" => [18u8, 0x13u8],
    "Settings:DevicePassword" => [18u8, 0x14u8],
    "Settings:Password" => [18u8, 0x15u8],
    "Settings:DeviceInformation" => [18u8, 0x16u8],
    "Settings:Model" => [18u8, 0x17u8],
    "Settings:IMEI" => [18u8, 0x18u8],
    "Settings:FriendlyName" => [18u8, 0x19u8],
    "Settings:OS" => [18u8, 0x1Au8],
    "Settings:OSLanguage" => [18u8, 0x1Bu8],
    "Settings:PhoneNumber" => [18u8, 0x1Cu8],
    "Settings:UserInformation" => [18u8, 0x1Du8],
    "Settings:EmailAddresses" => [18u8, 0x1Eu8],
    "Settings:SMTPAddress" => [18u8, 0x1Fu8],
    "Settings:UserAgent" => [18u8, 0x20u8],
    "Settings:EnableOutboundSMS" => [18u8, 0x21u8],
    "Settings:MobileOperator" => [18u8, 0x22u8],
    "Settings:PrimarySmtpAddress" => [18u8, 0x23u8],
    "Settings:Accounts" => [18u8, 0x24u8],
    "Settings:Account" => [18u8, 0x25u8],
    "Settings:AccountId" => [18u8, 0x26u8],
    "Settings:AccountName" => [18u8, 0x27u8],
    "Settings:UserDisplayName" => [18u8, 0x28u8],
    "Settings:SendDisabled" => [18u8, 0x29u8],
    "Settings:RightsManagementInformation" => [18u8, 0x2Bu8],
    "DocumentLibrary:LinkId" => [19u8, 0x05u8],
    "DocumentLibrary:DisplayName" => [19u8, 0x06u8],
    "DocumentLibrary:IsFolder" => [19u8, 0x07u8],
    "DocumentLibrary:CreationDate" => [19u8, 0x08u8],
    "DocumentLibrary:LastModifiedDate" => [19u8, 0x09u8],
    "DocumentLibrary:IsHidden" => [19u8, 0x0Au8],
    "DocumentLibrary:ContentLength" => [19u8, 0x0Bu8],
    "DocumentLibrary:ContentType" => [19u8, 0x0Cu8],
    "ItemOperations:ItemOperations" => [20u8, 0x05u8],
    "ItemOperations:Fetch" => [20u8, 0x06u8],
    "ItemOperations:Store" => [20u8, 0x07u8],
    "ItemOperations:Options" => [20u8, 0x08u8],
    "ItemOperations:Range" => [20u8, 0x09u8],
    "ItemOperations:Total" => [20u8, 0x0Au8],
    "ItemOperations:Properties" => [20u8, 0x0Bu8],
    "ItemOperations:Data" => [20u8, 0x0Cu8],
    "ItemOperations:Status" => [20u8, 0x0Du8],
    "ItemOperations:Response" => [20u8, 0x0Eu8],
    "ItemOperations:Version" => [20u8, 0x0Fu8],
    "ItemOperations:Schema" => [20u8, 0x10u8],
    "ItemOperations:Part" => [20u8, 0x11u8],
    "ItemOperations:EmptyFolderContents" => [20u8, 0x12u8],
    "ItemOperations:DeleteSubFolders" => [20u8, 0x13u8],
    "ItemOperations:UserName" => [20u8, 0x14u8],
    "ItemOperations:Password" => [20u8, 0x15u8],
    "ItemOperations:Move" => [20u8, 0x16u8],
    "ItemOperations:DstFldId" => [20u8, 0x17u8],
    "ItemOperations:ConversationId" => [20u8, 0x18u8],
    "ItemOperations:MoveAlways" => [20u8, 0x19u8],
    "ComposeMail:SendMail" => [21u8, 0x05u8],
    "ComposeMail:SmartForward" => [21u8, 0x06u8],
    "ComposeMail:SmartReply" => [21u8, 0x07u8],
    "ComposeMail:SaveInSentItems" => [21u8, 0x08u8],
    "ComposeMail:ReplaceMime" => [21u8, 0x09u8],
    "ComposeMail:Source" => [21u8, 0x0Bu8],
    "ComposeMail:FolderId" => [21u8, 0x0Cu8],
    "ComposeMail:ItemId" => [21u8, 0x0Du8],
    "ComposeMail:LongId" => [21u8, 0x0Eu8],
    "ComposeMail:InstanceId" => [21u8, 0x0Fu8],
    "ComposeMail:Mime" => [21u8, 0x10u8],
    "ComposeMail:ClientId" => [21u8, 0x11u8],
    "ComposeMail:Status" => [21u8, 0x12u8],
    "ComposeMail:AccountId" => [21u8, 0x13u8],
    "ComposeMail:Forwardees" => [21u8, 0x15u8],
    "ComposeMail:Forwardee" => [21u8, 0x16u8],
    "ComposeMail:Name" => [21u8, 0x17u8],
    "ComposeMail:Email" => [21u8, 0x18u8],
    "Email2:UmCallerID" => [22u8, 0x05u8],
    "Email2:UmUserNotes" => [22u8, 0x06u8],
    "Email2:UmAttDuration" => [22u8, 0x07u8],
    "Email2:UmAttOrder" => [22u8, 0x08u8],
    "Email2:ConversationId" => [22u8, 0x09u8],
    "Email2:ConversationIndex" => [22u8, 0x0Au8],
    "Email2:LastVerbExecuted" => [22u8, 0x0Bu8],
    "Email2:LastVerbExecutionTime" => [22u8, 0x0Cu8],
    "Email2:ReceivedAsBcc" => [22u8, 0x0Du8],
    "Email2:Sender" => [22u8, 0x0Eu8],
    "Email2:CalendarType" => [22u8, 0x0Fu8],
    "Email2:IsLeapMonth" => [22u8, 0x10u8],
    "Email2:AccountId" => [22u8, 0x11u8],
    "Email2:FirstDayOfWeek" => [22u8, 0x12u8],
    "Email2:MeetingMessageType" => [22u8, 0x13u8],
    "Email2:IsDraft" => [22u8, 0x15u8],
    "Email2:Bcc" => [22u8, 0x16u8],
    "Email2:Send" => [22u8, 0x17u8],
    "Notes:Subject" => [23u8, 0x05u8],
    "Notes:MessageClass" => [23u8, 0x06u8],
    "Notes:LastModifiedDate" => [23u8, 0x07u8],
    "Notes:Categories" => [23u8, 0x08u8],
    "Notes:Category" => [23u8, 0x09u8],
    "RightsManagement:RightsManagementSupport" => [24u8, 0x05u8],
    "RightsManagement:RightsManagementTemplates" => [24u8, 0x06u8],
    "RightsManagement:RightsManagementTemplate" => [24u8, 0x07u8],
    "RightsManagement:RightsManagementLicense" => [24u8, 0x08u8],
    "RightsManagement:EditAllowed" => [24u8, 0x09u8],
    "RightsManagement:ReplyAllowed" => [24u8, 0x0Au8],
    "RightsManagement:ReplyAllAllowed" => [24u8, 0x0Bu8],
    "RightsManagement:ForwardAllowed" => [24u8, 0x0Cu8],
    "RightsManagement:ModifyRecipientsAllowed" => [24u8, 0x0Du8],
    "RightsManagement:ExtractAllowed" => [24u8, 0x0Eu8],
    "RightsManagement:PrintAllowed" => [24u8, 0x0Fu8],
    "RightsManagement:ExportAllowed" => [24u8, 0x10u8],
    "RightsManagement:ProgrammaticAccessAllowed" => [24u8, 0x11u8],
    "RightsManagement:Owner" => [24u8, 0x12u8],
    "RightsManagement:ContentExpiryDate" => [24u8, 0x13u8],
    "RightsManagement:TemplateID" => [24u8, 0x14u8],
    "RightsManagement:TemplateName" => [24u8, 0x15u8],
    "RightsManagement:TemplateDescription" => [24u8, 0x16u8],
    "RightsManagement:ContentOwner" => [24u8, 0x17u8],
    "RightsManagement:RemoveRightsManagementProtection" => [24u8, 0x18u8],
    "Find:Find" => [25u8, 0x05u8],
    "Find:SearchId" => [25u8, 0x06u8],
    "Find:ExecuteSearch" => [25u8, 0x07u8],
    "Find:MailBoxSearchCriterion" => [25u8, 0x08u8],
    "Find:Query" => [25u8, 0x09u8],
    "Find:Status" => [25u8, 0x0Au8],
    "Find:FreeText" => [25u8, 0x0Bu8],
    "Find:Options" => [25u8, 0x0Cu8],
    "Find:Range" => [25u8, 0x0Du8],
    "Find:DeepTraversal" => [25u8, 0x0Eu8],
    "Find:Response" => [25u8, 0x11u8],
    "Find:Result" => [25u8, 0x12u8],
    "Find:Properties" => [25u8, 0x13u8],
    "Find:Preview" => [25u8, 0x14u8],
    "Find:HasAttachments" => [25u8, 0x15u8],
    "Find:Total" => [25u8, 0x16u8],
    "Find:DisplayCc" => [25u8, 0x17u8],
    "Find:DisplayBcc" => [25u8, 0x18u8],
    "Find:GalSearchCriterion" => [25u8, 0x19u8],
    "Find:MaxPictures" => [25u8, 0x20u8],
    "Find:MaxSize" => [25u8, 0x21u8],
    "Find:Picture" => [25u8, 0x22u8],
};

/// Map a namespace URI (the `xmlns`/`xmlns:*` value) to its [MS-ASWBXML]
/// code page. Code pages ARE namespaces: page 0 is AirSync, 1 Contacts, …
/// Returns `None` for any URI this profile does not support.
fn namespace_to_code_page(ns: &str) -> Option<u8> {
    match ns {
        "AirSync:" => Some(0),
        "Contacts:" => Some(1),
        "Email:" => Some(2),
        "Calendar:" => Some(4),
        "Move:" | "MoveItems:" => Some(5),
        "GetItemEstimate:" => Some(6),
        "FolderHierarchy:" => Some(7),
        "MeetingResponse:" => Some(8),
        "Tasks:" => Some(9),
        "ResolveRecipients:" => Some(10),
        "ValidateCert:" => Some(11),
        "Contacts2:" => Some(12),
        "Ping:" => Some(13),
        "Provision:" => Some(14),
        "Search:" => Some(15),
        "GAL:" => Some(16),
        "AirSyncBase:" => Some(17),
        "Settings:" => Some(18),
        "DocumentLibrary:" => Some(19),
        "ItemOperations:" => Some(20),
        "ComposeMail:" => Some(21),
        "Email2:" => Some(22),
        "Notes:" => Some(23),
        "RightsManagement:" => Some(24),
        "Find:" => Some(25),
        _ => None,
    }
}

/// Resolve a namespace URI to its WBXML code page. [MS-ASWBXML] §3 writes the
/// namespaces of its worked example without the trailing colon
/// (`xmlns="AirSync"`, `xmlns:airsyncbase="AirSyncBase"`), while the command
/// reference sections use the colon form ("AirSyncBase:"); both resolve to the
/// same code page.
fn namespace_uri_to_code_page(uri: &str) -> Option<u8> {
    namespace_to_code_page(uri).or_else(|| {
        let with_colon = format!("{uri}:");
        namespace_to_code_page(&with_colon)
    })
}

/// Resolve an element name to its (code page, token) pair for encoding.
/// A qualified name ("Contacts:NickName") is authoritative and resolves
/// exactly, independent of the ambient namespace hint; an unqualified name
/// resolves against the hinted code page when one is given, else by its
/// unique local name across all pages. Returns `None` when the name is not
/// a [MS-ASWBXML] token at all (the caller turns that into an error).
fn find_encode_tag(qualified_or_local: &str, override_cp: Option<u8>) -> Option<(u8, u8)> {
    // A qualified name ("Contacts:NickName") is authoritative: resolve it
    // exactly, independent of the ambient namespace hint. This lets legacy
    // alias entries (e.g. Contacts:NickName -> Contacts2 code page) encode
    // correctly even inside a Contacts-namespaced subtree.
    if qualified_or_local.contains(':')
        && let Some(&pair) = NAME_TO_TAG.get(qualified_or_local)
    {
        return Some((pair[0], pair[1]));
    }

    if let Some(&pair) = NAME_TO_TAG.get(qualified_or_local) {
        if let Some(cp) = override_cp {
            if pair[0] == cp {
                return Some((pair[0], pair[1]));
            }
        } else {
            return Some((pair[0], pair[1]));
        }
    }

    for (&pair, &name) in TAG_TO_NAME.entries() {
        let local = name.rsplit_once(':').map_or(name, |(_, local)| local);
        if local == qualified_or_local {
            if let Some(ocp) = override_cp {
                if pair[0] == ocp {
                    return Some((pair[0], pair[1]));
                }
            } else {
                return Some((pair[0], pair[1]));
            }
        }
    }
    None
}

/// Resource bounds applied while an untrusted WBXML body is expanded into XML.
///
/// Every field is a hard ceiling: `Wbxml::decode_with` returns an error the
/// moment the body would cross it, so a hostile body cannot turn a bounded
/// request into an unbounded allocation. The defaults leave headroom over any
/// well-formed EAS request (the EAS ingress caps a request body at
/// `crate::eas::MAX_BODY_SIZE`, 1 MiB) while staying far below what an
/// unconstrained expansion allows — a 1 MiB body of one-byte tag tokens
/// expands to tens of MiB of XML (`<Collection>`/`</Collection>` per token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WbxmlLimits {
    /// Maximum number of nested open elements.
    pub max_depth: usize,
    /// Maximum number of elements in the whole document.
    pub max_elements: usize,
    /// Maximum byte length of one string value (`STR_I`, or one `STR_T` entry).
    pub max_string_len: usize,
    /// Maximum byte length of the document's string table.
    pub max_string_table_len: usize,
    /// Maximum byte length of one `OPAQUE` value.
    pub max_opaque_len: usize,
    /// Maximum byte length of the expanded XML document.
    pub max_output_bytes: usize,
}

impl WbxmlLimits {
    /// The limits `Wbxml::decode` applies.
    ///
    /// The output ceiling is the worst case for the 1 MiB EAS ingress cap: one
    /// byte of tag token expands to at most a 15-byte `<CollectionId>`-length
    /// element plus its `END` byte.
    pub const DEFAULT: Self = Self {
        max_depth: 64,
        max_elements: 100_000,
        max_string_len: 8 * 1024 * 1024,
        max_string_table_len: 1024 * 1024,
        max_opaque_len: 8 * 1024 * 1024,
        max_output_bytes: 16 * 1024 * 1024,
    };

    /// Limits for a request body the gateway has already read into
    /// `body_bytes`.
    ///
    /// [`Self::DEFAULT`] assumes the 1 MiB ingress cap, but a `SendMail` body is
    /// admitted up to the derived attachment ceiling (25 MiB * 4/3 + 1 MiB by
    /// default, see `eas::handle`), and a legitimate attachment is one OPAQUE
    /// value larger than 8 MiB. The per-value ceilings therefore rise to the
    /// body length — no value can be larger than the body it arrived in — and
    /// the output ceiling to the base64 expansion of it, so a body the ingress
    /// accepted can never be refused by a fixed codec limit. Nothing here is
    /// attacker-controlled beyond the ingress cap the caller already enforced.
    pub fn for_request_body(body_bytes: usize) -> Self {
        // Base64 grows a body by 4/3; XML escaping grows a TEXT value by up to
        // 5x. Escaping only ever applies to text, and a value past the default
        // per-value ceiling is an attachment (base64 in the MIME), so the text
        // allowance is 5x the body CAPPED at 5x that ceiling: a 34 MiB body of
        // `&` then reserves tens of MiB rather than the 172 MiB an uncapped 5x
        // would allow, while every legitimate request still fits (a 4 MiB
        // attachment body decodes to under 6 MiB, a 4 MiB text body to 20 MiB).
        let base64 = body_bytes
            .div_ceil(3)
            .saturating_mul(4)
            .saturating_add(1024 * 1024);
        let text = body_bytes
            .min(Self::DEFAULT.max_string_len)
            .saturating_mul(5)
            .saturating_add(1024 * 1024);
        let expansion = base64.max(text);
        Self {
            max_string_len: Self::DEFAULT.max_string_len.max(body_bytes),
            max_opaque_len: Self::DEFAULT.max_opaque_len.max(body_bytes),
            max_output_bytes: Self::DEFAULT.max_output_bytes.max(expansion),
            ..Self::DEFAULT
        }
    }
}

impl Default for WbxmlLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Policy for a NUL byte (`#x00`) inside an element's text value.
///
/// An inline string ends at the encoding's termination character ([WBXML1.2]
/// §5.1, §5.8.4.1), so a NUL inside the value cannot be represented: written
/// verbatim it silently truncates everything after it. XML 1.0 forbids the
/// character outright (§2.2), so a value carrying one is already malformed
/// upstream. OPAQUE (byte-array) values are length-prefixed and always keep
/// their NULs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NulPolicy {
    /// Drop the NUL and keep the rest of the value (the `encode` default).
    Strip,
    /// Refuse to encode the document instead of changing the value.
    Reject,
}

/// Minimum length, in bytes, at which the encoder keeps a value as a shared
/// `Bytes` segment instead of copying it into the inline buffer.
pub const SHARED_MIN_LEN: usize = 4096;

/// One piece of an encoded WBXML document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// A byte range of the encoder's own inline buffer.
    Inline(Range<usize>),
    /// A value the encoder never copied into the inline buffer.
    Shared(Bytes),
}

/// An encoded WBXML document as a list of byte segments.
///
/// Values at or above [`SHARED_MIN_LEN`] are kept as `Bytes` handles, so a
/// multi-megabyte body or attachment is neither copied into the encoder's
/// output buffer nor copied again when the response is written. Callers that
/// need one contiguous buffer use [`Segments::into_vec`] or
/// [`Segments::into_bytes`]; a document made only of inline segments is
/// returned without any copy at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Segments {
    inline: Vec<u8>,
    parts: SmallVec<[Part; 4]>,
}

impl Segments {
    /// Total length of the document in bytes.
    pub fn len(&self) -> usize {
        self.parts.iter().fold(0usize, |total, part| {
            total.saturating_add(match part {
                Part::Inline(range) => range.len(),
                Part::Shared(bytes) => bytes.len(),
            })
        })
    }

    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Whether any value was kept out of the inline buffer.
    pub fn has_shared(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, Part::Shared(_)))
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// The document's bytes, segment by segment.
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.parts.iter().map(|part| match part {
            Part::Inline(range) => self.inline.get(range.clone()).unwrap_or_default(),
            Part::Shared(bytes) => bytes.as_ref(),
        })
    }

    /// The document's segments as owned handles, for a vectored write.
    ///
    /// `Bytes::slice` panics on an out-of-range range, so the ranges must be
    /// trusted: they are only ever produced by `EncodeSink` from `buf.len()`
    /// boundaries of this very buffer, and `Segments` has no public
    /// constructor that takes a `Part`.
    pub fn into_parts(self) -> impl Iterator<Item = Bytes> {
        let inline = Bytes::from(self.inline);
        self.parts.into_iter().map(move |part| match part {
            Part::Inline(range) => inline.slice(range),
            Part::Shared(bytes) => bytes,
        })
    }

    /// Concatenate the segments into one buffer, without copying a document
    /// that is already contiguous.
    pub fn into_vec(self) -> Vec<u8> {
        let total = self.len();
        let Segments { inline, parts } = self;
        if is_contiguous(&inline, &parts) {
            return inline;
        }
        let mut out = Vec::with_capacity(total);
        for part in &parts {
            match part {
                Part::Inline(range) => {
                    out.extend_from_slice(inline.get(range.clone()).unwrap_or_default());
                }
                Part::Shared(bytes) => out.extend_from_slice(bytes),
            }
        }
        out
    }

    /// Concatenate the segments into one `Bytes`, without copying a document
    /// that is already contiguous.
    pub fn into_bytes(self) -> Bytes {
        let total = self.len();
        let Segments { inline, parts } = self;
        if is_contiguous(&inline, &parts) {
            return Bytes::from(inline);
        }
        let inline = Bytes::from(inline);
        let mut out = BytesMut::with_capacity(total);
        for part in &parts {
            match part {
                Part::Inline(range) => {
                    out.extend_from_slice(inline.get(range.clone()).unwrap_or_default());
                }
                Part::Shared(bytes) => out.extend_from_slice(bytes),
            }
        }
        out.freeze()
    }
}

/// Whether `parts` is exactly one inline range covering the whole buffer, i.e.
/// concatenating it would be a pure copy.
fn is_contiguous(inline: &[u8], parts: &[Part]) -> bool {
    matches!(parts, [Part::Inline(range)] if range.start == 0 && range.end == inline.len())
}

/// The decoder's output buffer, refusing to grow past `limit`.
///
/// Every append is checked BEFORE the bytes are copied in, so the expanded
/// document can never exceed the limit — this is not a size check on a buffer
/// that has already been built. A value whose escaped or base64 form is larger
/// than itself claims that exact length first ([`XmlOutput::push_escaped`],
/// [`XmlOutput::push_base64`]), so the limit also bounds the transient: nothing
/// outside the buffer is allocated for a value the document cannot hold.
struct XmlOutput {
    text: String,
    limit: usize,
}

impl XmlOutput {
    fn new(limit: usize, reserve: usize) -> Self {
        Self {
            text: String::with_capacity(reserve.min(limit)),
            limit,
        }
    }

    #[inline]
    fn push_str(&mut self, s: &str) -> Result<()> {
        if self.text.len().saturating_add(s.len()) > self.limit {
            return Err(Self::over_limit(self.limit));
        }
        self.text.push_str(s);
        Ok(())
    }

    /// Append `s` as XML character data, escaped the way
    /// `quick_xml::escape::partial_escape` does it (`&`/CR become five bytes,
    /// `<`/`>` four).
    ///
    /// The escaped length is claimed before the escape runs, so a value that
    /// cannot fit is refused without ever materialising the escaped copy of it.
    #[inline]
    fn push_escaped(&mut self, s: &str) -> Result<()> {
        let need = Self::escaped_len(s);
        if self.text.len().saturating_add(need) > self.limit {
            return Err(Self::over_limit(self.limit));
        }
        if need == s.len() {
            self.text.push_str(s);
            return Ok(());
        }
        self.text.reserve(need);
        let mut rest = s;
        while let Some(at) = rest.find(['&', '<', '>', '\r']) {
            let (head, tail) = rest.split_at(at);
            self.text.push_str(head);
            let (escapee, tail) = tail.split_at(1);
            self.text.push_str(match escapee {
                "&" => "&amp;",
                "<" => "&lt;",
                ">" => "&gt;",
                _ => "&#13;",
            });
            rest = tail;
        }
        self.text.push_str(rest);
        Ok(())
    }

    /// Length of `s` once escaped by `push_escaped`.
    fn escaped_len(s: &str) -> usize {
        let mut len = s.len();
        for &b in s.as_bytes() {
            match b {
                b'&' | b'\r' => len = len.saturating_add(4),
                b'<' | b'>' => len = len.saturating_add(3),
                _ => {}
            }
        }
        len
    }

    /// Append `raw` as base64 text, under the output ceiling.
    ///
    /// The encoded length is exact, so a value that cannot fit is refused
    /// before the encoded copy of it is allocated.
    #[inline]
    fn push_base64(&mut self, raw: &[u8]) -> Result<()> {
        let need = raw.len().div_ceil(3).saturating_mul(4);
        if self.text.len().saturating_add(need) > self.limit {
            return Err(Self::over_limit(self.limit));
        }
        self.text.reserve(need);
        base64::engine::general_purpose::STANDARD.encode_string(raw, &mut self.text);
        Ok(())
    }

    /// Append one whole element tag — `<name>` or `</name>` — under a single
    /// bound check. The pieces are atomic, so one claim bounds all of them, and
    /// the unchecked appends after it stay mergeable into one copy: a check
    /// between every piece is what costs on a document with thousands of tags.
    #[inline]
    fn push_tag(&mut self, closing: bool, name: &str) -> Result<()> {
        let need = name.len().saturating_add(if closing { 3 } else { 2 });
        if self.text.len().saturating_add(need) > self.limit {
            return Err(Self::over_limit(self.limit));
        }
        self.text.reserve(need);
        self.text.push('<');
        if closing {
            self.text.push('/');
        }
        self.text.push_str(name);
        self.text.push('>');
        Ok(())
    }

    /// Kept out of line so the per-token check above stays two instructions and
    /// the formatting machinery does not sit in the decoder's hot loop.
    #[cold]
    #[inline(never)]
    fn over_limit(limit: usize) -> anyhow::Error {
        anyhow!(
            "WBXML decode: expanded XML exceeds the {}-byte output limit",
            limit
        )
    }

    fn into_string(self) -> String {
        self.text
    }
}

/// The encoder's sink: the inline byte buffer, the shared values kept out of
/// it, and the NUL policy for text values.
struct EncodeSink {
    buf: Vec<u8>,
    parts: SmallVec<[Part; 4]>,
    inline_start: usize,
    nul: NulPolicy,
}

impl EncodeSink {
    fn new(nul: NulPolicy) -> Self {
        Self {
            buf: Vec::from([0x03, 0x01, 0x6A, 0x00]),
            parts: SmallVec::new(),
            inline_start: 0,
            nul,
        }
    }

    fn push(&mut self, byte: u8) {
        self.buf.push(byte);
    }

    fn extend(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn buf_mut(&mut self) -> &mut Vec<u8> {
        &mut self.buf
    }

    /// Record `value` as a shared segment: everything written so far becomes
    /// one inline range, and later writes start a new one after it.
    fn push_shared(&mut self, value: Bytes) {
        if self.buf.len() > self.inline_start {
            self.parts
                .push(Part::Inline(self.inline_start..self.buf.len()));
        }
        self.inline_start = self.buf.len();
        self.parts.push(Part::Shared(value));
    }

    fn finish(mut self) -> Segments {
        if self.buf.len() > self.inline_start {
            self.parts
                .push(Part::Inline(self.inline_start..self.buf.len()));
        }
        Segments {
            inline: self.buf,
            parts: self.parts,
        }
    }
}

/// WBXML codec for the [MS-ASWBXML] v20250520 profile: the only wire format
/// Exchange ActiveSync clients speak. `decode` turns a WBXML request body
/// into the in-memory XML this gateway's handlers parse; `encode` turns a
/// response template back into WBXML bytes. Both directions are fail-closed
/// per [MS-ASWBXML] §2.1.3 (see `decode`/`encode` for the exact contracts).
pub struct Wbxml;

impl Default for Wbxml {
    fn default() -> Self {
        Self::new()
    }
}

impl Wbxml {
    pub fn new() -> Self {
        Wbxml
    }

    /// Read a multi-byte unsigned integer ([WBXML1.2] §8.1.2.1): 7 bits of
    /// payload per byte, high bit set on every byte but the last.
    fn read_mb_uint(bytes: &[u8], pos: &mut usize) -> Result<u32> {
        let mut result: u32 = 0;
        let mut count = 0usize;
        loop {
            let b = *bytes
                .get(*pos)
                .ok_or_else(|| anyhow!("Truncated WBXML mb_u_int32"))?;
            *pos = pos.saturating_add(1);
            result = result
                .checked_mul(128)
                .and_then(|v| v.checked_add(u32::from(b & 0x7F)))
                .ok_or_else(|| anyhow!("WBXML mb_u_int32 overflow"))?;
            count = count.saturating_add(1);
            if count > 5 {
                return Err(anyhow!("WBXML mb_u_int32 too large"));
            }
            if (b & 0x80) == 0 {
                break;
            }
        }
        Ok(result)
    }

    /// Read an inline string token's payload: raw bytes up to (not
    /// including) the terminating NUL, which is consumed as UTF-8.
    /// Read a NUL-terminated STR_I value as a slice of the payload: the caller
    /// escapes it straight into the output, so no intermediate `String` is
    /// allocated per string token.
    fn read_inline_str<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a str> {
        let rest = bytes
            .get(*pos..)
            .ok_or_else(|| anyhow!("Unterminated STR_I string"))?;
        let len = memchr::memchr(0, rest).ok_or_else(|| anyhow!("Unterminated STR_I string"))?;
        let end = pos.saturating_add(len);
        let s = std::str::from_utf8(bytes.get(*pos..end).unwrap_or_default())?;
        *pos = end.saturating_add(1);
        Ok(s)
    }

    /// Decode a WBXML body into this gateway's in-memory XML form, with the
    /// [`WbxmlLimits::DEFAULT`] resource bounds.
    pub fn decode(&self, bytes: &[u8]) -> Result<String> {
        self.decode_with(&WbxmlLimits::DEFAULT, bytes)
    }

    /// Decode a WBXML body into this gateway's in-memory XML form.
    ///
    /// Fail-closed per [MS-ASWBXML] §2.1.3: the algorithm uses no string
    /// tables, entities, processing instructions, or attribute encoding, so
    /// the corresponding [WBXML1.2] global tokens and tag tokens carrying
    /// the attribute bit are errors, as are unknown (code page, token)
    /// pairs, data outside the single root element, and truncated or
    /// header-only bodies. Two tokens are accepted leniently despite not
    /// being produced by Exchange: `ENTITY` (0x02), a legal WBXML character
    /// reference, and `STR_T` (0x83), which can only index the (always
    /// empty in this profile) string table. A body already starting with
    /// `<` is passed through unchanged (the callers' plain-XML escape
    /// hatch); that copy is exactly the input size and is checked against
    /// `max_output_bytes` too, so the output ceiling holds on every path.
    ///
    /// Every allocation the expansion can force is bounded by `limits`: the
    /// number of elements, the nesting depth, one string/`OPAQUE` value, the
    /// string table, and the total expanded XML (checked before each append,
    /// so the buffer never grows past it). The decoded document's root code
    /// page is its default namespace: root-page tags expand unqualified,
    /// SWITCH_PAGE-reached tags keep their `Prefix:` form.
    pub fn decode_with(&self, limits: &WbxmlLimits, bytes: &[u8]) -> Result<String> {
        if bytes.is_empty() {
            return Err(anyhow!("Empty WBXML payload"));
        }
        if bytes.first() == Some(&b'<') {
            if bytes.len() > limits.max_output_bytes {
                return Err(anyhow!(
                    "WBXML decode: {} bytes of plain XML exceeds the {}-byte output limit",
                    bytes.len(),
                    limits.max_output_bytes
                ));
            }
            return Ok(std::str::from_utf8(bytes)?.to_owned());
        }

        let mut pos = 0usize;
        let _version = *bytes
            .get(pos)
            .ok_or_else(|| anyhow!("Missing WBXML version"))?;
        pos = pos.saturating_add(1);
        let _public_id = Self::read_mb_uint(bytes, &mut pos)?;
        let _charset = Self::read_mb_uint(bytes, &mut pos)?;
        let str_table_len = usize::try_from(Self::read_mb_uint(bytes, &mut pos)?)
            .map_err(|_| anyhow!("Invalid WBXML string table length"))?;
        if str_table_len > limits.max_string_table_len {
            return Err(anyhow!(
                "WBXML decode: string table of {str_table_len} bytes exceeds the {}-byte limit",
                limits.max_string_table_len
            ));
        }
        let str_table_end = pos
            .checked_add(str_table_len)
            .ok_or_else(|| anyhow!("WBXML string table length overflows"))?;
        let string_table = bytes
            .get(pos..str_table_end)
            .ok_or_else(|| anyhow!("WBXML string table exceeds payload"))?;
        pos = str_table_end;

        let mut current_code_page = 0u8;
        let mut entity_reference = String::new();
        // The code page the root element was decoded on: the document's
        // default namespace (see the tag-emission note below).
        let mut root_code_page: Option<u8> = None;
        let mut seen_root = false;
        let mut element_count = 0usize;
        // Every name comes from `TAG_TO_NAME` (`&'static str`), and the
        // root-page rule only takes a `rsplit(':')` slice of it, so the open
        // element stack needs no owned `String` per element.
        let mut xml_stack: Vec<&'static str> = Vec::new();
        const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n";
        // WBXML expands to XML at roughly 2–4x, so reserve the expansion up
        // front (the declaration is already accounted for) instead of growing
        // through a dozen reallocations for a large Sync response. The reserve
        // is clamped to the output limit, so a body far larger than the limit
        // cannot force a matching allocation before the first check runs.
        let mut output = XmlOutput::new(
            limits.max_output_bytes,
            XML_DECL.len().saturating_add(bytes.len().saturating_mul(2)),
        );
        output.push_str(XML_DECL)?;

        while pos < bytes.len() {
            // A WBXML document's body is exactly one element; character data
            // outside it — after the root closes, or before the root opens —
            // is malformed, not content to silently parse.
            if seen_root && xml_stack.is_empty() {
                return Err(anyhow!("WBXML data after root element"));
            }
            let token = *bytes
                .get(pos)
                .ok_or_else(|| anyhow!("Truncated WBXML token"))?;
            pos = pos.saturating_add(1);
            if !seen_root && matches!(token, STR_I | STR_T | ENTITY | OPAQUE) {
                return Err(anyhow!("WBXML data before root element"));
            }

            match token {
                SWITCH_PAGE => {
                    if pos >= bytes.len() {
                        return Err(anyhow!("WBXML SWITCH_PAGE missing code page"));
                    }
                    current_code_page = *bytes
                        .get(pos)
                        .ok_or_else(|| anyhow!("WBXML SWITCH_PAGE missing code page"))?;
                    pos = pos.saturating_add(1);
                }
                END => {
                    let Some(tag) = xml_stack.pop() else {
                        return Err(anyhow!("WBXML END with no open element"));
                    };
                    output.push_tag(true, tag)?;
                }
                STR_I => {
                    let content = Self::read_inline_str(bytes, &mut pos)?;
                    if content.len() > limits.max_string_len {
                        return Err(anyhow!(
                            "WBXML decode: inline string of {} bytes exceeds the {}-byte limit",
                            content.len(),
                            limits.max_string_len
                        ));
                    }
                    output.push_escaped(content)?;
                }
                STR_T => {
                    let offset = usize::try_from(Self::read_mb_uint(bytes, &mut pos)?)
                        .map_err(|_| anyhow!("Invalid STR_T offset"))?;
                    if offset >= string_table.len() {
                        return Err(anyhow!("STR_T offset outside string table"));
                    }
                    let mut end = offset;
                    while let Some(&b) = string_table.get(end) {
                        if b == 0 {
                            break;
                        }
                        end = end.saturating_add(1);
                    }
                    let content = std::str::from_utf8(
                        string_table
                            .get(offset..end)
                            .ok_or_else(|| anyhow!("STR_T slice outside string table"))?,
                    )?;
                    if content.len() > limits.max_string_len {
                        return Err(anyhow!(
                            "WBXML decode: string-table value of {} bytes exceeds the {}-byte limit",
                            content.len(),
                            limits.max_string_len
                        ));
                    }
                    output.push_escaped(content)?;
                }
                ENTITY => {
                    let ent = Self::read_mb_uint(bytes, &mut pos)?;
                    entity_reference.clear();
                    let _ = write!(entity_reference, "&#{ent};");
                    output.push_str(&entity_reference)?;
                }
                OPAQUE => {
                    let len = usize::try_from(Self::read_mb_uint(bytes, &mut pos)?)
                        .map_err(|_| anyhow!("Invalid OPAQUE length"))?;
                    if len > limits.max_opaque_len {
                        return Err(anyhow!(
                            "WBXML decode: OPAQUE value of {len} bytes exceeds the {}-byte limit",
                            limits.max_opaque_len
                        ));
                    }
                    let end = pos
                        .checked_add(len)
                        .ok_or_else(|| anyhow!("OPAQUE length overflows"))?;
                    let opaque = bytes
                        .get(pos..end)
                        .ok_or_else(|| anyhow!("OPAQUE data exceeds payload"))?;
                    pos = end;
                    output.push_base64(opaque)?;
                }
                LITERAL => {
                    return Err(anyhow!("LITERAL token unsupported in this profile"));
                }
                // [MS-ASWBXML] §2.1.3: the algorithm does not use string
                // tables, entities, processing instructions, or attribute
                // encoding. The corresponding [WBXML1.2] global tokens
                // (EXT_I_0/1/2, PI, LITERAL_C, EXT_T_0/1/2, LITERAL_A,
                // EXT_0/1/2, LITERAL_AC) and tag tokens carrying the
                // attribute bit are rejected instead of being guessed at;
                // ENTITY (0x02) and STR_T (0x83) are accepted leniently
                // (see the method doc) though Exchange never emits them.
                0x40..=0x44 => {
                    return Err(anyhow!(
                        "WBXML token 0x{:02x} (EXT_I/PI/LITERAL_C) is not used by [MS-ASWBXML] \u{a7}2.1.3",
                        token
                    ));
                }
                0x80..=0x82 => {
                    return Err(anyhow!(
                        "WBXML token 0x{:02x} (EXT_T) is not used by [MS-ASWBXML] \u{a7}2.1.3",
                        token
                    ));
                }
                0xC0..=0xC2 => {
                    return Err(anyhow!(
                        "WBXML token 0x{:02x} (EXT) is not used by [MS-ASWBXML] \u{a7}2.1.3",
                        token
                    ));
                }
                0x84 | 0xC4 => {
                    return Err(anyhow!(
                        "WBXML token 0x{:02x} (LITERAL_A/LITERAL_AC) is not used by [MS-ASWBXML] \u{a7}2.1.3",
                        token
                    ));
                }
                _ => {
                    if (token & 0x80) != 0 {
                        return Err(anyhow!(
                            "WBXML tag token 0x{:02x} carries attributes, but attribute encoding is not used by [MS-ASWBXML] \u{a7}2.1.3",
                            token
                        ));
                    }
                    let has_content = (token & 0x40) != 0;
                    let tag_id = token & 0x3F;
                    let Some(name) = TAG_TO_NAME.get(&[current_code_page, tag_id]) else {
                        return Err(anyhow!(
                            "WBXML decode: unknown tag code page {} token 0x{:02x}",
                            current_code_page,
                            tag_id
                        ));
                    };
                    if element_count >= limits.max_elements {
                        return Err(anyhow!(
                            "WBXML decode: document exceeds the {}-element limit",
                            limits.max_elements
                        ));
                    }
                    element_count = element_count.saturating_add(1);
                    if xml_stack.len() >= limits.max_depth {
                        return Err(anyhow!(
                            "WBXML decode: element nesting exceeds the {}-level depth limit",
                            limits.max_depth
                        ));
                    }
                    root_code_page.get_or_insert(current_code_page);
                    seen_root = true;
                    // WBXML code pages ARE namespaces: the document's
                    // root page is its default namespace, so tags on
                    // that page expand UNQUALIFIED while tags reached
                    // through a SWITCH_PAGE keep their prefix
                    // (e.g. `<AirSyncBase:Body>` inside a Sync
                    // document rooted on the AirSync page). This
                    // matches the XML a real Exchange WBXML-to-XML
                    // expansion produces.
                    let display_name = if current_code_page == root_code_page.unwrap_or(u8::MAX) {
                        name.rsplit(':').next().unwrap_or(name)
                    } else {
                        name
                    };
                    output.push_tag(false, display_name)?;
                    if has_content {
                        xml_stack.push(display_name);
                    } else {
                        output.push_tag(true, display_name)?;
                    }
                }
            }
        }

        if !seen_root {
            return Err(anyhow!("WBXML document has no root element"));
        }
        if let Some(outermost) = xml_stack.first() {
            if xml_stack.len() > 1 {
                return Err(anyhow!(
                    "Truncated WBXML: {} unclosed elements, outermost <{outermost}>",
                    xml_stack.len()
                ));
            }
            return Err(anyhow!("Truncated WBXML: unclosed element <{outermost}>"));
        }

        Ok(output.into_string())
    }

    /// Encode the in-memory XML form into WBXML bytes.
    ///
    /// Fail-closed symmetrically with `decode`: processing instructions and
    /// DOCTYPE cannot be represented and are errors; an element's only
    /// representable attributes are namespace declarations (any other
    /// attribute, a malformed or duplicated attribute, or a declared
    /// namespace URI that maps to no [MS-ASWBXML] code page is an error,
    /// never silently dropped); character data outside the document
    /// element is an error. Character content is aggregated per element —
    /// split Text/CData/entity-reference segments encode as one STR_I, or
    /// one OPAQUE carrying the raw bytes for byte-array-typed elements
    /// ([MS-ASDTYPE] §2.7.1). An undeclared prefix that names a canonical
    /// [MS-ASWBXML] namespace still resolves to its own code page so
    /// decode output re-encodes without re-declaration; unqualified
    /// descendants fall back to the root's code page.
    ///
    /// A NUL inside a text value is stripped ([`NulPolicy::Strip`]): an
    /// inline string is NUL-terminated, so writing it verbatim would truncate
    /// the value on the wire.
    pub fn encode(&self, xml: &str) -> Result<Vec<u8>> {
        self.encode_with(NulPolicy::Strip, xml)
    }

    /// Encode the in-memory XML form into WBXML bytes under `nul`.
    pub fn encode_with(&self, nul: NulPolicy, xml: &str) -> Result<Vec<u8>> {
        self.encode_segments_with(nul, xml).map(Segments::into_vec)
    }

    /// Encode the in-memory XML form into WBXML segments, with
    /// [`NulPolicy::Strip`].
    ///
    /// Values at or above [`SHARED_MIN_LEN`] are returned as [`Part::Shared`]
    /// handles instead of being copied into the inline buffer, so the caller
    /// can write them straight to the wire (see `eas::wbxml_body`).
    pub fn encode_segments(&self, xml: &str) -> Result<Segments> {
        self.encode_segments_with(NulPolicy::Strip, xml)
    }

    /// Encode the in-memory XML form into WBXML segments under `nul`.
    pub fn encode_segments_with(&self, nul: NulPolicy, xml: &str) -> Result<Segments> {
        let mut buf = EncodeSink::new(nul);
        let mut current_code_page = 0u8;
        // The root element's code page once it resolves. A decoded EAS
        // document carries no xmlns declarations, yet by the decode
        // convention its root page IS the document's default namespace, so
        // unqualified descendant names resolve against it.
        let mut implicit_root_cp: Option<u8> = None;
        let mut ns_stack: Vec<Option<u8>> = Vec::new();
        let mut prefix_ns_stack: Vec<PrefixBindings> = Vec::new();
        // Parallel stack: whether each open element carries a byte-array value
        // that must be OPAQUE-encoded ([MS-ASDTYPE] §2.7.1).
        let mut byte_array_stack: Vec<bool> = Vec::new();
        // Character content of the current element, accumulated across
        // quick-xml's Text/CData/GeneralRef events and flushed as a single
        // WBXML token when the element boundary is reached: a byte-array
        // element's base64 can arrive split (CDATA + text, entity refs),
        // and per-event encoding would emit one OPAQUE or STR_I per
        // segment instead of one token per element.
        let mut pending_text = String::new();

        let mut reader = quick_xml::Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut event_buf = Vec::new();

        loop {
            match reader.read_event_into(&mut event_buf) {
                Ok(quick_xml::events::Event::Start(ref e)) => {
                    write_pending_content(&mut buf, &byte_array_stack, &mut pending_text)?;
                    let at_root = ns_stack.is_empty();
                    let (new_prefixes, ns_cp) = encode_namespace_attributes(e)?;
                    prefix_ns_stack.push(new_prefixes);
                    ns_stack.push(ns_cp);

                    let qname = e.name();
                    let full_name = qname.as_ref();
                    let (local_name, effective_cp) = if let Some((prefix, local)) =
                        full_name.split_once(':')
                    {
                        let prefix_cp = match resolve_prefix_binding(prefix, &prefix_ns_stack)? {
                            Some(cp) => Some(cp),
                            // An undeclared prefix that names a [MS-ASWBXML]
                            // namespace (the canonical prefixes this codec's
                            // own decode output uses, e.g. "AirSyncBase")
                            // resolves to that code page, so a decoded
                            // document re-encodes without re-declaration.
                            None => namespace_uri_to_code_page(prefix),
                        };
                        (
                            local,
                            prefix_cp
                                .or(ns_cp)
                                .or_else(|| ns_stack.iter().rev().find_map(|&x| x)),
                        )
                    } else {
                        (
                            full_name,
                            ns_cp
                                .or_else(|| ns_stack.iter().rev().find_map(|&x| x))
                                .or(implicit_root_cp),
                        )
                    };

                    // Track byte-array-typed elements: their content MUST be
                    // transmitted as WBXML OPAQUE data with raw bytes
                    // ([MS-ASDTYPE] §2.7.1), not as an inline base64 string.
                    let resolved = find_encode_tag(local_name, effective_cp);
                    if at_root && let Some((cp, _)) = resolved {
                        implicit_root_cp = Some(cp);
                    }
                    byte_array_stack
                        .push(resolved.is_some_and(|(cp, token)| is_byte_array_element(cp, token)));

                    self.encode_open_tag(
                        &mut buf,
                        &mut current_code_page,
                        local_name,
                        effective_cp,
                        true,
                    )?;
                }
                Ok(quick_xml::events::Event::Empty(ref e)) => {
                    write_pending_content(&mut buf, &byte_array_stack, &mut pending_text)?;
                    let (new_prefixes, ns_cp) = encode_namespace_attributes(e)?;
                    prefix_ns_stack.push(new_prefixes);

                    let qname = e.name();
                    let full_name = qname.as_ref();
                    let (local_name, effective_cp) = if let Some((prefix, local)) =
                        full_name.split_once(':')
                    {
                        let prefix_cp = match resolve_prefix_binding(prefix, &prefix_ns_stack)? {
                            Some(cp) => Some(cp),
                            // Undeclared canonical prefixes resolve to their
                            // own code page (see the Start arm note).
                            None => namespace_uri_to_code_page(prefix),
                        };
                        (
                            local,
                            prefix_cp
                                .or(ns_cp)
                                .or_else(|| ns_stack.iter().rev().find_map(|&x| x)),
                        )
                    } else {
                        (
                            full_name,
                            ns_cp
                                .or_else(|| ns_stack.iter().rev().find_map(|&x| x))
                                .or(implicit_root_cp),
                        )
                    };

                    self.encode_open_tag(
                        &mut buf,
                        &mut current_code_page,
                        local_name,
                        effective_cp,
                        false,
                    )?;

                    prefix_ns_stack.pop();
                }
                Ok(quick_xml::events::Event::Text(ref e)) => {
                    if ns_stack.is_empty() && !e.is_empty() {
                        return Err(anyhow!(
                            "XML encode error: character data outside the document element"
                        ));
                    }
                    pending_text.push_str(e.as_ref());
                }
                Ok(quick_xml::events::Event::GeneralRef(ref r)) => {
                    let text = resolve_xml_reference_strict(r.as_ref()).ok_or_else(|| {
                        anyhow!(
                            "XML encode error: unsupported entity reference &{};",
                            r.as_ref()
                        )
                    })?;
                    if ns_stack.is_empty() {
                        return Err(anyhow!(
                            "XML encode error: character data outside the document element"
                        ));
                    }
                    pending_text.push_str(&text);
                }
                Ok(quick_xml::events::Event::CData(ref c)) => {
                    // CDATA carries the same character content as a text
                    // node, only unescaped in source form. Borrowed, not
                    // copied: the aggregated buffer owns the bytes.
                    let content = c.as_ref();
                    if ns_stack.is_empty() && !content.is_empty() {
                        return Err(anyhow!(
                            "XML encode error: character data outside the document element"
                        ));
                    }
                    pending_text.push_str(content);
                }
                // WBXML has no representation for processing instructions or
                // a DTD; silently dropping them would lose document meaning.
                Ok(quick_xml::events::Event::PI(ref pi)) => {
                    return Err(anyhow!(
                        "XML encode error: processing instruction <?{}?> cannot be represented in WBXML",
                        pi.as_ref()
                    ));
                }
                Ok(quick_xml::events::Event::DocType(ref d)) => {
                    return Err(anyhow!(
                        "XML encode error: DOCTYPE cannot be represented in WBXML: {}",
                        d.as_ref()
                    ));
                }
                Ok(quick_xml::events::Event::End(_)) => {
                    // The pending content belongs to the element being
                    // closed, so flush before popping its byte-array flag.
                    write_pending_content(&mut buf, &byte_array_stack, &mut pending_text)?;
                    ns_stack.pop();
                    prefix_ns_stack.pop();
                    byte_array_stack.pop();
                    buf.push(END);
                }
                Ok(quick_xml::events::Event::Eof) => {
                    // Fail closed symmetrically with `decode`: a document whose
                    // element stack is still open is TRUNCATED, and encoding it
                    // would emit unbalanced END tokens that no decoder accepts.
                    if !ns_stack.is_empty() {
                        return Err(anyhow!(
                            "XML encode error: truncated XML with {} unclosed element(s)",
                            ns_stack.len()
                        ));
                    }
                    break;
                }
                Err(e) => return Err(anyhow!("XML encode error: {e:?}")),
                _ => {}
            }
            event_buf.clear();
        }

        Ok(buf.finish())
    }

    /// Emit one element's open tag: resolve the name to its (code page,
    /// token) pair — with a page switch first when the element lives on
    /// another page — and set the content bit ([WBXML1.2] §8.1) when the
    /// element has a matching End token to come. Unknown names are errors.
    fn encode_open_tag(
        &self,
        sink: &mut EncodeSink,
        current_cp: &mut u8,
        name_str: &str,
        hint_cp: Option<u8>,
        has_content: bool,
    ) -> Result<()> {
        if let Some((cp, tag_id)) = find_encode_tag(name_str, hint_cp) {
            if cp != *current_cp {
                sink.push(SWITCH_PAGE);
                sink.push(cp);
                *current_cp = cp;
            }
            let token = if has_content { tag_id | 0x40 } else { tag_id };
            sink.push(token);
            return Ok(());
        }
        Err(anyhow!("WBXML encode: unknown tag '{}'", name_str))
    }
}

/// Namespace declarations made by one element: `(prefix, its code page)`,
/// `None` when the declared URI is not a [MS-ASWBXML] namespace (an error when
/// the prefix is used).
///
/// `None` for the whole binding set means "this element declares no prefixes",
/// which is every element in EAS traffic except the document root. It costs one
/// null pointer on the scope stack and allocates nothing — the previous
/// `HashMap` was built (allocating) once per element, and every one of those
/// maps was empty.
type PrefixBindings = Option<Box<[(Box<str>, Option<u8>)]>>;

/// Collect the namespace bindings an element's attributes declare.
///
/// [MS-ASWBXML] §2.1.3 defines no attribute encoding, so an element's only
/// representable attributes are its namespace declarations; every other
/// attribute, a malformed attribute, or a duplicated attribute name is a
/// hard error rather than silent data loss on the wire. Namespace URIs
/// that map to no [MS-ASWBXML] code page are also hard errors — an
/// explicitly declared-but-unsupported namespace must not be silently
/// re-encoded under a different page. Returns the `xmlns:*` prefix
/// bindings (innermost scope) and the default-namespace code page.
fn encode_namespace_attributes(
    e: &quick_xml::events::BytesStart<'_>,
) -> Result<(PrefixBindings, Option<u8>)> {
    // Every `Vec` here starts empty and stays empty for an element with no
    // attributes, so the common case (every element but the root) allocates
    // nothing at all.
    let mut prefixes: Vec<(Box<str>, Option<u8>)> = Vec::new();
    let mut default_cp: Option<u8> = None;
    // Keys stay BORROWED from the element (`QName` is `Copy`), so duplicate
    // detection needs no per-attribute `String`.
    let mut seen_keys: Vec<&str> = Vec::new();
    for attr in e.attributes() {
        let attr = attr.map_err(|err| anyhow!("XML encode error: malformed attribute: {err}"))?;
        let key: &str = attr.key.into_inner();
        if seen_keys.contains(&key) {
            return Err(anyhow!("XML encode error: duplicate attribute '{key}'"));
        }
        seen_keys.push(key);
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| anyhow!("XML encode error: invalid namespace value '{key}': {err}"))?;
        if key == "xmlns" {
            // The default namespace applies to this element immediately,
            // so an unrecognized URI is unrepresentable right here.
            default_cp = Some(namespace_uri_to_code_page(value.as_ref()).ok_or_else(|| {
                anyhow!(
                    "XML encode error: default namespace URI '{}' is not a [MS-ASWBXML] namespace",
                    value
                )
            })?);
        } else if key.starts_with("xmlns:") && key.len() > "xmlns:".len() {
            let prefix = &key["xmlns:".len()..];
            prefixes.push((prefix.into(), namespace_uri_to_code_page(value.as_ref())));
        } else {
            return Err(anyhow!(
                "XML encode error: attribute '{key}' cannot be represented in WBXML: [MS-ASWBXML] \u{a7}2.1.3 defines no attribute encoding"
            ));
        }
    }
    let bindings = if prefixes.is_empty() {
        None
    } else {
        Some(prefixes.into_boxed_slice())
    };
    Ok((bindings, default_cp))
}

/// Resolve a prefix that is in scope for an element to its code page.
///
/// The innermost declaration wins (XML scoping). `Ok(Some(cp))` when the
/// binding names a known namespace; `Ok(None)` when the prefix is genuinely
/// undeclared (the canonical-prefix fallback in the caller applies); and
/// `Err` when the prefix is explicitly bound to a namespace URI this codec
/// does not support — an unrepresentable binding must never be silently
/// overridden by the canonical-prefix or ambient-page fallbacks.
fn resolve_prefix_binding(prefix: &str, prefix_ns_stack: &[PrefixBindings]) -> Result<Option<u8>> {
    match prefix_ns_stack.iter().rev().find_map(|bindings| {
        bindings
            .as_deref()?
            .iter()
            .find(|(declared, _)| &**declared == prefix)
            .map(|(_, cp)| *cp)
    }) {
        Some(Some(cp)) => Ok(Some(cp)),
        Some(None) => Err(anyhow!(
            "XML encode error: prefix '{prefix}' is declared with a namespace URI that is not a [MS-ASWBXML] namespace"
        )),
        None => Ok(None),
    }
}

/// Byte-array-typed elements whose content MUST be transmitted as WBXML
/// OPAQUE data carrying raw bytes ([MS-ASDTYPE] §2.7.1: "Elements with a
/// byte array structure MUST be encoded and transmitted as [WBXML1.2] opaque
/// data"), with the in-memory XML representation holding the base64 text.
/// The inventory is the complete set of elements the EAS specs type as a byte
/// array; `wbxml_conformance_byte_array_inventory_matches_specs` pins it
/// against the spec text:
///
/// - AirSyncBase:Content ([MS-ASAIRS] §2.2.2.15: "string data type byte
///   array"), code page 17 token 0x1F.
/// - GAL:Data ([MS-ASCMD] §2.2.3.39.1/§2.2.3.39.3/§2.2.3.39.4, the binary
///   contact photo data in Find/ResolveRecipients/Search responses), code
///   page 16 token 0x12.
/// - ComposeMail:Mime ([MS-ASCMD] §2.2.3.109: "transferred as an opaque BLOB
///   within the WBXML tags"), code page 21 token 0x10.
/// - ItemOperations:ConversationId ([MS-ASCON] §2.2.2.3.1), Search:ConversationId
///   (§2.2.2.3.2), Email2:ConversationId (§2.2.2.3.3; also [MS-ASEMAIL]
///   §2.2.2.21 "transferred as an opaque binary large object"), and
///   Email2:ConversationIndex (§2.2.2.4; [MS-ASEMAIL] §2.2.2.22), code pages
///   20/15/22 tokens 0x18/0x20/0x09/0x0A.
///
/// Elements that merely carry base64 of binary data but are typed "string"
/// (§2.7) stay inline strings: ItemOperations:Data ([MS-ASCMD] §2.2.3.39.2
/// attachment/document fetch content), Contacts:Picture ([MS-ASCNTC]
/// §2.2.2.58 contact photo), and the ResolveRecipients/ValidateCert
/// certificate elements. Email:GlobalObjId is included deliberately: it is
/// not typed byte array, but its value is a raw binary structure
/// ([MS-ASEMAIL] §2.2.2.37 ABNF) that clients transmit inside an opaque
/// BLOB, and the pair keeps encode/decode symmetric for it; note the spec
/// retires the element in favor of Calendar:UID at protocol version 16.0+.
fn is_byte_array_element(code_page: u8, token: u8) -> bool {
    // Byte-array elements ([MS-ASDTYPE] §2.7.1) encode as WBXML OPAQUE with
    // the raw bytes; the XML form carries the same bytes base64-encoded.
    matches!(
        (code_page, token),
        (2, 0x34)     // Email:GlobalObjId ([MS-ASEMAIL] §2.2.2.37 raw-binary ABNF)
            | (15, 0x20) // Search:ConversationId ([MS-ASCON] §2.2.2.3.2)
            | (16, 0x12) // GAL:Data ([MS-ASCMD] §2.2.3.39.1/3/4)
            | (17, 0x1F) // AirSyncBase:Content ([MS-ASAIRS] §2.2.2.15)
            | (20, 0x18) // ItemOperations:ConversationId ([MS-ASCON] §2.2.2.3.1)
            | (21, 0x10) // ComposeMail:Mime ([MS-ASCMD] §2.2.3.109)
            | (22, 0x09) // Email2:ConversationId ([MS-ASEMAIL] §2.2.2.21)
            | (22, 0x0A) // Email2:ConversationIndex ([MS-ASEMAIL] §2.2.2.22)
    )
}

/// Flush the character content accumulated for the current element as one
/// WBXML token. Content must be aggregated before encoding: a byte-array
/// element's base64 text can legally arrive split across Text, CData, and
/// entity-reference events ([MS-ASDTYPE] §2.7.1), and per-event encoding
/// would emit a separate OPAQUE — or STR_I — per segment, corrupting the
/// wire instead of transmitting one value.
fn write_pending_content(
    sink: &mut EncodeSink,
    byte_array_stack: &[bool],
    pending: &mut String,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    write_element_content(sink, byte_array_stack, pending)?;
    pending.clear();
    Ok(())
}

/// Write one element's character content. Byte-array elements carry base64
/// text in the XML representation, which is decoded and emitted as OPAQUE
/// data with raw bytes ([MS-ASDTYPE] §2.7.1); every other element uses an
/// inline string (STR_I).
fn write_element_content(
    sink: &mut EncodeSink,
    byte_array_stack: &[bool],
    text: &mut String,
) -> Result<()> {
    let is_byte_array = byte_array_stack.last().copied().unwrap_or(false);
    if !is_byte_array {
        return write_inline_string(sink, text);
    }
    // A byte-array value is usually an attachment, so its buffer is given up
    // instead of being kept alive for the rest of the document.
    let mut compact = std::mem::take(text);
    // xsd:base64Binary tolerates whitespace anywhere in the value, so
    // pretty-printed or split segments must not break the decode.
    compact.retain(|c| !c.is_ascii_whitespace());
    let raw = base64::engine::general_purpose::STANDARD
        .decode(compact.as_str())
        .map_err(|e| anyhow!("WBXML encode: invalid base64 in byte-array element: {e}"))?;
    sink.push(OPAQUE);
    write_mb_uint(sink.buf_mut(), raw.len() as u64);
    if raw.len() < SHARED_MIN_LEN {
        sink.extend(&raw);
    } else {
        sink.push_shared(Bytes::from(raw));
    }
    Ok(())
}

/// Write one inline-string value as `STR_I`, the bytes, and the NUL terminator
/// ([WBXML1.2] §5.1, §5.8.4.1).
///
/// The value is NUL-terminated on the wire, so a NUL inside it cannot be
/// represented: it is stripped ([`NulPolicy::Strip`]) or refused
/// ([`NulPolicy::Reject`]) — never written verbatim, which would silently
/// truncate everything after it. Values at or above [`SHARED_MIN_LEN`] become
/// shared segments so a large body is never copied into the inline buffer.
fn write_inline_string(sink: &mut EncodeSink, text: &mut String) -> Result<()> {
    let has_nul = memchr::memchr(0, text.as_bytes()).is_some();
    if has_nul && sink.nul == NulPolicy::Reject {
        return Err(anyhow!(
            "WBXML encode: element text contains a NUL, which an inline string terminated by the encoding's NUL ([WBXML1.2] \u{a7}5.1, \u{a7}5.8.4.1) cannot carry"
        ));
    }
    sink.push(STR_I);
    if text.len() < SHARED_MIN_LEN {
        for chunk in text.split('\0') {
            sink.extend(chunk.as_bytes());
        }
        sink.push(0x00);
        return Ok(());
    }
    // The value becomes shared segments, so its buffer moves into the document
    // instead of being copied; `pending` starts over with a fresh one.
    let value = Bytes::from(std::mem::take(text));
    if !has_nul {
        sink.push_shared(value);
    } else {
        // A run shorter than the share threshold is copied into the inline
        // buffer instead of becoming a segment of its own: a value alternating
        // one byte and one NUL would otherwise become a segment — and, through
        // `eas::wbxml_body`, a response frame — per byte.
        let mut from = 0usize;
        for at in memchr::memchr_iter(0, &value) {
            push_run(sink, &value, from..at);
            from = at.saturating_add(1);
        }
        push_run(sink, &value, from..value.len());
    }
    sink.push(0x00);
    Ok(())
}

/// Share `run` of `value` if it is worth a segment, otherwise copy it inline.
fn push_run(sink: &mut EncodeSink, value: &Bytes, run: std::ops::Range<usize>) {
    if run.is_empty() {
        return;
    }
    if run.len() < SHARED_MIN_LEN {
        if let Some(small) = value.get(run) {
            sink.extend(small);
        }
    } else {
        sink.push_shared(value.slice(run));
    }
}

/// Write a multi-byte unsigned integer ([WBXML1.2] §8.1.2.1): 7 bits per
/// byte, high bit set on all but the final byte, big-endian.
fn write_mb_uint(buf: &mut Vec<u8>, mut value: u64) {
    let mut octets: smallvec::SmallVec<[u8; 10]> = smallvec::SmallVec::new();
    loop {
        octets.push(u8::try_from(value & 0x7F).unwrap_or_default());
        value >>= 7;
        if value == 0 {
            break;
        }
    }
    for (i, b) in octets.iter().enumerate().rev() {
        buf.push(if i == 0 { *b } else { *b | 0x80 });
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;
