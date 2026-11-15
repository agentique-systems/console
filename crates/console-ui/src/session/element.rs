//! The element that draws one frame of a [`SessionView`] (spec §7.2).
//!
//! The frame is built in **prepaint**, when the pane's bounds are known: the size the daemon
//! is told, the document model's plan, and the positions of the blocks all come from the same
//! bounds in the same frame. The children are laid out as roots and placed at absolute
//! positions, the way GPUI's own virtualised lists place their items.

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, Element, ElementId, Entity,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Point, Size, Style, Window,
    relative,
};

use super::view::SessionView;

/// One child of a frame and where it goes.
pub(super) struct Piece {
    /// The child.
    pub element: AnyElement,
    /// Its top-left corner, in window coordinates.
    pub origin: Point<Pixels>,
    /// The space to lay it out in; `None` when the frame builder laid it out already, to
    /// learn its height.
    pub space: Option<Size<AvailableSpace>>,
}

/// What a frame draws, in paint order: later pieces are on top and later in the tab order.
#[derive(Default)]
pub(super) struct BuiltFrame {
    /// The children.
    pub pieces: Vec<Piece>,
    /// The frame saw something that the next frame must take up (a size to confirm, a height
    /// that differs from the model's): one more frame is wanted.
    pub wants_frame: bool,
}

/// The element of a [`SessionView`]: as large as the view, drawing what
/// [`SessionView::build_frame`] builds for its bounds.
pub(super) struct FrameElement {
    pub view: Entity<SessionView>,
}

impl IntoElement for FrameElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for FrameElement {
    type RequestLayoutState = ();
    type PrepaintState = BuiltFrame;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mut frame = self.view.update(cx, |view, cx| view.build_frame(bounds, window, cx));
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for piece in &mut frame.pieces {
                if let Some(space) = piece.space {
                    piece.element.layout_as_root(space, window, cx);
                }
                piece.element.prepaint_at(piece.origin, window, cx);
            }
        });
        if frame.wants_frame {
            // A notification during a draw is dropped: ask once the draw is over.
            let view = self.view.downgrade();
            window.defer(cx, move |_, cx| {
                view.update(cx, |_, cx| cx.notify()).ok();
            });
        }
        frame
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        frame: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for piece in &mut frame.pieces {
                piece.element.paint(window, cx);
            }
        });
    }
}
