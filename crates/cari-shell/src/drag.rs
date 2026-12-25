//! Dragging files out of the window (OLE `DoDragDrop`).

use std::io;

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, S_OK,
};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DoDragDrop, IDropSource,
    IDropSource_Impl,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows_core::{BOOL, HRESULT, implement};

use crate::{FolderItems, Ole};

/// How a drag out of the window ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropResult {
    Copied,
    Moved,
    Linked,
    /// Dropped, but the target reported no effect: a same-drive
    /// "optimized move" done by the target itself, or a target that took
    /// nothing. The files may have changed.
    Dropped,
    /// Esc, or let go where nothing accepts files.
    Cancelled,
}

/// Drags the files out of the window until the left mouse button is
/// released; the target decides copy, move or link as in Explorer. The
/// paths should share one folder: when they do not, only the first path's
/// folder's items are dragged. Call it on the window's thread while the
/// left button is held; it returns when the drag ends.
pub fn drag_out(paths: &[String]) -> io::Result<DropResult> {
    let _ole = Ole::init()?;
    let items = FolderItems::of(paths)?;
    // SAFETY: the children are valid IDs relative to `folder`.
    let data: IDataObject = unsafe {
        items
            .folder
            .GetUIObjectOf(HWND::default(), &items.children, None)
    }?;
    let source: IDropSource = DropSource.into();
    let mut effect = DROPEFFECT(0);
    // SAFETY: both objects live across the call, which runs its own modal
    // loop on this (OLE) thread.
    let hr = unsafe {
        DoDragDrop(
            &data,
            &source,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
            &mut effect,
        )
    };
    match hr {
        DRAGDROP_S_DROP => Ok(if effect.0 & DROPEFFECT_MOVE.0 != 0 {
            DropResult::Moved
        } else if effect.0 & DROPEFFECT_COPY.0 != 0 {
            DropResult::Copied
        } else if effect.0 & DROPEFFECT_LINK.0 != 0 {
            DropResult::Linked
        } else {
            DropResult::Dropped
        }),
        DRAGDROP_S_CANCEL => Ok(DropResult::Cancelled),
        other => Err(windows::core::Error::from_hresult(other).into()),
    }
}

/// Ends the drag when the left button is let go, cancels it on Esc.
#[implement(IDropSource)]
struct DropSource;

impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drop_source_follows_the_button_and_esc() {
        let source: IDropSource = DropSource.into();
        // SAFETY: plain calls on our own object.
        unsafe {
            assert_eq!(
                source.QueryContinueDrag(true, MK_LBUTTON),
                DRAGDROP_S_CANCEL
            );
            assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), S_OK);
            assert_eq!(
                source.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)),
                DRAGDROP_S_DROP
            );
            assert_eq!(
                source.GiveFeedback(DROPEFFECT_COPY),
                DRAGDROP_S_USEDEFAULTCURSORS
            );
        }
    }

    #[test]
    fn drag_out_refuses_no_paths() {
        assert!(drag_out(&[]).is_err());
    }
}
