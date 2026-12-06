//! Conversion shared by the call and type hierarchy handlers.
//!
//! LSP's `CallHierarchyItem` and `TypeHierarchyItem` carry the same fields, as
//! do their MCP-facing DTOs, so both families convert through one pair of
//! functions instead of two copies.

use std::num::NonZeroU32;

use super::dto::{
    CallHierarchyPrepareResult, CheckedHierarchyItem, HierarchyItem, MAX_POSITION_VALUE,
    Position2D, PositionDegradation, Range, TypeHierarchyResult, lsp_kind_to_u32,
};
use super::encoding_ctx::EncodingCtx;
use super::navigation::ItemBudget;

/// The fields common to an LSP call or type hierarchy item, in the routed
/// server's coordinates.
pub(super) struct LspHierarchyItem {
    pub(super) name: String,
    pub(super) kind: lsp_types::SymbolKind,
    pub(super) detail: Option<String>,
    pub(super) uri: lsp_types::Uri,
    pub(super) range: lsp_types::Range,
    pub(super) selection_range: lsp_types::Range,
    pub(super) data: Option<serde_json::Value>,
}

impl From<lsp_types::CallHierarchyItem> for LspHierarchyItem {
    fn from(item: lsp_types::CallHierarchyItem) -> Self {
        Self {
            name: item.name,
            kind: item.kind,
            detail: item.detail,
            uri: item.uri,
            range: item.range,
            selection_range: item.selection_range,
            data: item.data,
        }
    }
}

impl From<lsp_types::TypeHierarchyItem> for LspHierarchyItem {
    fn from(item: lsp_types::TypeHierarchyItem) -> Self {
        Self {
            name: item.name,
            kind: item.kind,
            detail: item.detail,
            uri: item.uri,
            range: item.range,
            selection_range: item.selection_range,
            data: item.data,
        }
    }
}

impl From<LspHierarchyItem> for lsp_types::CallHierarchyItem {
    fn from(item: LspHierarchyItem) -> Self {
        Self {
            name: item.name,
            kind: item.kind,
            tags: None,
            detail: item.detail,
            uri: item.uri,
            range: item.range,
            selection_range: item.selection_range,
            data: item.data,
        }
    }
}

impl From<LspHierarchyItem> for lsp_types::TypeHierarchyItem {
    fn from(item: LspHierarchyItem) -> Self {
        Self {
            name: item.name,
            kind: item.kind,
            tags: None,
            detail: item.detail,
            uri: item.uri,
            range: item.range,
            selection_range: item.selection_range,
            data: item.data,
        }
    }
}

/// Clamps a normalized range to [`MAX_POSITION_VALUE`], so an item mcpls emits
/// (an end-of-line sentinel or a minified line) can be passed back to the
/// walking tools, which reject larger values.
fn clamp_to_input_limit(mut range: Range) -> Range {
    // Both values are at least 1 and so is the limit, so `min` never yields zero.
    let clamp = |value: NonZeroU32| {
        NonZeroU32::new(value.get().min(MAX_POSITION_VALUE)).unwrap_or(NonZeroU32::MIN)
    };
    for position in [&mut range.start, &mut range.end] {
        *position = Position2D::from_mcp(clamp(position.line()), clamp(position.character()));
    }
    range
}

/// Convert an LSP hierarchy item into its MCP form, normalizing both ranges
/// into 1-based coordinates through `ctx` and clamping them to the input limit.
pub(super) async fn hierarchy_item_to_mcp<Lsp>(item: Lsp, ctx: &EncodingCtx) -> HierarchyItem
where
    Lsp: Into<LspHierarchyItem>,
{
    let item = item.into();
    let out_of_workspace = ctx.is_out_of_workspace(&item.uri);
    let range = clamp_to_input_limit(ctx.normalize_range(&item.uri, item.range).await);
    let selection_range =
        clamp_to_input_limit(ctx.normalize_range(&item.uri, item.selection_range).await);

    HierarchyItem {
        name: item.name,
        kind: lsp_kind_to_u32(item.kind),
        detail: item.detail,
        uri: item.uri,
        range,
        selection_range,
        data: item.data,
        out_of_workspace,
    }
}

/// The converted items of one hierarchy prepare or walk response, before they
/// are wrapped in the tool-specific result type.
pub(super) struct HierarchyItems {
    items: Vec<HierarchyItem>,
    truncated: bool,
    positions_degraded: Option<PositionDegradation>,
}

impl From<HierarchyItems> for CallHierarchyPrepareResult {
    fn from(converted: HierarchyItems) -> Self {
        Self {
            items: converted.items,
            truncated: converted.truncated,
            positions_degraded: converted.positions_degraded,
        }
    }
}

impl From<HierarchyItems> for TypeHierarchyResult {
    fn from(converted: HierarchyItems) -> Self {
        Self {
            items: converted.items,
            truncated: converted.truncated,
            positions_degraded: converted.positions_degraded,
        }
    }
}

/// Admits the LSP items under the item cap and converts them into 1-based MCP
/// items, recording truncation and position degradation.
///
/// Not filtered to workspace roots: a read-only location outside the workspace
/// (stdlib, a dependency) is normal navigation, see `lsp_locations_to_mcp`.
pub(super) async fn convert_items<Lsp>(
    response: Option<Vec<Lsp>>,
    ctx: &EncodingCtx,
) -> HierarchyItems
where
    Lsp: Into<LspHierarchyItem>,
{
    let mut budget = ItemBudget::new();
    let lsp_items = budget.admit(response.unwrap_or_default());
    let mut items = Vec::with_capacity(lsp_items.len());
    for item in lsp_items {
        items.push(hierarchy_item_to_mcp(item, ctx).await);
    }
    HierarchyItems {
        items,
        truncated: budget.truncated(),
        positions_degraded: ctx.positions_degraded(),
    }
}

/// Convert an MCP hierarchy item (1-based) back into an LSP item in `ctx`'s
/// negotiated encoding -- the inverse of [`hierarchy_item_to_mcp`].
///
/// `uri` is the already-parsed form of `item`'s own URI.
pub(super) async fn hierarchy_item_to_lsp<Lsp>(
    item: CheckedHierarchyItem,
    uri: lsp_types::Uri,
    ctx: &EncodingCtx,
) -> Lsp
where
    Lsp: From<LspHierarchyItem>,
{
    let range = ctx.denormalize_range(&uri, item.range).await;
    let selection_range = ctx.denormalize_range(&uri, item.selection_range).await;

    Lsp::from(LspHierarchyItem {
        name: item.name,
        // `SymbolKind: From<u32>` is infallible (see `lsp_kind_to_u32`'s
        // docs), so this exactly reverses the forward conversion.
        kind: lsp_types::SymbolKind::from(item.kind),
        detail: item.detail,
        uri,
        range,
        selection_range,
        data: item.data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::translator::dto::Position2D;
    use crate::bridge::translator::testing::test_ctx;

    fn lsp_type_item(uri: &lsp_types::Uri) -> lsp_types::TypeHierarchyItem {
        let range = lsp_types::Range {
            start: lsp_types::Position {
                line: 2,
                character: 4,
            },
            end: lsp_types::Position {
                line: 3,
                character: 0,
            },
        };
        lsp_types::TypeHierarchyItem {
            name: "Base".to_string(),
            kind: lsp_types::SymbolKind::from(5),
            tags: None,
            detail: Some("class".to_string()),
            uri: uri.clone(),
            range,
            selection_range: range,
            data: Some(serde_json::json!({"usr": "c:@S@Base"})),
        }
    }

    #[tokio::test]
    async fn end_of_line_sentinel_is_clamped_and_round_trips_without_rejection() {
        let ctx = test_ctx();
        let uri = lsp_types::Uri::from("file:///a.cpp");
        let mut item = lsp_type_item(&uri);
        item.range.end.character = 2_147_483_647;
        item.selection_range.end.character = 2_147_483_647;

        let dto: HierarchyItem = hierarchy_item_to_mcp(item, &ctx).await;
        assert_eq!(dto.range.end.character().get(), MAX_POSITION_VALUE);
        assert_eq!(
            dto.selection_range.end.character().get(),
            MAX_POSITION_VALUE
        );
        assert!(CheckedHierarchyItem::from_client(dto).is_ok());
    }

    #[tokio::test]
    async fn one_conversion_serves_both_prepare_results() {
        let ctx = test_ctx();
        let uri = lsp_types::Uri::from("file:///a.cpp");
        let type_item = lsp_type_item(&uri);
        let call_item = lsp_types::CallHierarchyItem {
            name: type_item.name.clone(),
            kind: type_item.kind,
            tags: None,
            detail: type_item.detail.clone(),
            uri: type_item.uri.clone(),
            range: type_item.range,
            selection_range: type_item.selection_range,
            data: type_item.data.clone(),
        };

        let call: CallHierarchyPrepareResult =
            convert_items(Some(vec![call_item]), &ctx).await.into();
        let types: TypeHierarchyResult = convert_items(Some(vec![type_item]), &ctx).await.into();

        assert_eq!(
            serde_json::to_value(&call).unwrap(),
            serde_json::to_value(&types).unwrap()
        );
        assert_eq!(call.items.len(), 1);
        assert!(!call.truncated);
    }

    #[tokio::test]
    async fn a_missing_response_converts_to_no_items() {
        let converted: TypeHierarchyResult =
            convert_items::<lsp_types::TypeHierarchyItem>(None, &test_ctx())
                .await
                .into();
        assert!(converted.items.is_empty());
        assert!(!converted.truncated);
    }

    #[tokio::test]
    async fn type_item_round_trips_through_mcp_form() {
        let ctx = test_ctx();
        let uri = lsp_types::Uri::from("file:///a.cpp");
        let original = lsp_type_item(&uri);

        let dto: HierarchyItem = hierarchy_item_to_mcp(original.clone(), &ctx).await;
        assert_eq!(dto.kind, 5);
        assert_eq!(dto.range.start, Position2D::at(3, 5));

        let back: lsp_types::TypeHierarchyItem =
            hierarchy_item_to_lsp(CheckedHierarchyItem::from_client(dto).unwrap(), uri, &ctx).await;
        assert_eq!(back, original);
    }

    #[tokio::test]
    async fn call_item_converts_through_the_same_path() {
        let ctx = test_ctx();
        let uri = lsp_types::Uri::from("file:///a.cpp");
        let item = lsp_type_item(&uri);
        let call = lsp_types::CallHierarchyItem {
            name: item.name,
            kind: item.kind,
            tags: None,
            detail: item.detail,
            uri: item.uri,
            range: item.range,
            selection_range: item.selection_range,
            data: item.data,
        };

        let dto: HierarchyItem = hierarchy_item_to_mcp(call.clone(), &ctx).await;
        let back: lsp_types::CallHierarchyItem = hierarchy_item_to_lsp(
            CheckedHierarchyItem::from_client(dto).unwrap(),
            call.uri.clone(),
            &ctx,
        )
        .await;
        assert_eq!(back, call);
    }
}
