pub(crate) mod context;
pub(crate) mod flashcards;
pub(crate) mod latex;
pub(crate) mod markdown;
pub(crate) mod panel;
pub(crate) mod provider;
pub(crate) mod store;

pub(crate) use panel::AiChatController;

use crate::RnCanvas;
use crate::collaboration::{ChatEvent, set_chat_event_handler};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

thread_local! {
    static CONTROLLERS: RefCell<Vec<Weak<AiChatController>>> = const { RefCell::new(Vec::new()) };
    static HANDLER_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn init() {
    HANDLER_INSTALLED.with(|installed| {
        if !installed.replace(true) {
            set_chat_event_handler(|canvas, event| {
                dispatch_chat_event(canvas, event);
            });
        }
    });
}

pub(crate) fn register_controller(controller: &Rc<AiChatController>) {
    CONTROLLERS.with(|list| {
        let mut list = list.borrow_mut();
        list.retain(|weak| {
            weak.upgrade()
                .is_some_and(|existing| !Rc::ptr_eq(&existing, controller))
        });
        list.push(Rc::downgrade(controller));
    });
}

pub(crate) fn unregister_controller(controller: &Rc<AiChatController>) {
    CONTROLLERS.with(|list| {
        list.borrow_mut().retain(|weak| {
            weak.upgrade()
                .is_some_and(|existing| !Rc::ptr_eq(&existing, controller))
        });
    });
}

pub(crate) fn dispatch_chat_event(canvas: &RnCanvas, event: ChatEvent) {
    let targets: Vec<Rc<AiChatController>> = CONTROLLERS.with(|list| {
        let mut list = list.borrow_mut();
        let mut upgraded = Vec::with_capacity(list.len());
        list.retain(|weak| {
            if let Some(ctrl) = weak.upgrade() {
                upgraded.push(ctrl);
                true
            } else {
                false
            }
        });
        upgraded
    });
    for ctrl in targets {
        ctrl.handle_chat_event(canvas, &event);
    }
}
