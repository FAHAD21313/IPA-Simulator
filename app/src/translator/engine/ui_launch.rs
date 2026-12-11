//! Modelled UIApplicationMain delegate-launch lifecycle for
//! the dynamic engine.
//!
//! Extracted from engine.rs in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns the engine side of the modelled UIKit launch: jumping
//! to guest lifecycle IMPs through the sentinel callback
//! stack, finishing/pumping stages, and advancing the launch
//! stage machine as modelled returns arrive. Shared guest-side
//! state lives in the loader. The interpreter mirror is
//! cpu::ui_launch.

use super::{DynEngine, GUEST_CALLBACK_SENTINEL, GuestState, UI_PRESERVE_X0, UiStage};

impl DynEngine {
    /// Jump to a guest lifecycle IMP through the sentinel callback
    /// stack, marking the return for `ui_advance`.
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    fn ui_jump(
        &mut self,
        state: &mut GuestState,
        imp: u64,
        self_obj: u64,
        sel_va: u64,
        arg2: u64,
        arg3: u64,
        arg4: u64,
    ) {
        let caller_lr = self.ui_launch.as_ref().map_or(0, |u| u.caller_lr);
        self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
        state.x[0] = self_obj;
        state.x[1] = sel_va;
        state.x[2] = arg2;
        state.x[3] = arg3;
        state.x[4] = arg4;
        state.x[30] = GUEST_CALLBACK_SENTINEL;
        state.pc = imp;
    }

    /// Finish the modelled launch: resume the UIApplicationMain
    /// caller with result 0 in x0.
    fn ui_finish(&mut self, state: &mut GuestState, ret_pc: u64) {
        self.ui_launch = None;
        state.x[0] = 0;
        state.pc = ret_pc;
    }

    /// Execute one due run-loop unit of work (CF timer, main-queue
    /// block, or due dispatch_after block) as a UI-stage callback.
    /// Returns true when a jump was staged.
    fn ui_pump_once(&mut self, state: &mut GuestState) -> bool {
        let caller_lr = self.ui_launch.as_ref().map_or(0, |u| u.caller_lr);
        let now = self.ctx.image.ca_current_media_time();
        if let Some((callback, info)) = self.ctx.image.due_timer(now) {
            self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
            state.x[0] = info;
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            state.pc = callback;
            return true;
        }
        if let Some(block) = self.ctx.image.dispatch_pop_main_block()
            && let Some(invoke) = self.ctx.image.block_invoke(block)
        {
            self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
            state.x[0] = block;
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            state.pc = invoke;
            return true;
        }
        if let Some(block) = self.ctx.image.dispatch_pop_due_after(now)
            && let Some(invoke) = self.ctx.image.block_invoke(block)
        {
            self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
            state.x[0] = block;
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            state.pc = invoke;
            return true;
        }
        false
    }

    /// Advance the modelled UIApplicationMain lifecycle.
    /// `result` is the just-completed callback's Bool result
    /// (Some) or None when entering a stage for the first time.
    /// Sets `state.pc` to the next guest IMP to run, or finishes
    /// (pc = caller return address, x0 = 0).
    pub(super) fn ui_advance(
        &mut self,
        state: &mut GuestState,
        ret_pc: u64,
        mut result: Option<bool>,
        raw_x0: u64,
    ) {
        for _ in 0..128 {
            let Some(mut launch) = self.ui_launch.take() else {
                return;
            };
            match launch.stage {
                UiStage::WillFinish => {
                    if result.is_none() {
                        if let Some((imp, sel)) = self.ctx.image.find_imp(
                            launch.delegate_class,
                            "application:willFinishLaunchingWithOptions:",
                        ) {
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, launch.delegate, sel, launch.app, 0, 0);
                            return;
                        }
                        result = Some(true);
                    }
                    if result == Some(false) {
                        self.ui_finish(state, ret_pc);
                        return;
                    }
                    launch.stage = UiStage::DidFinish;
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::DidFinish => {
                    if result.is_none() {
                        if let Some((imp, sel)) = self.ctx.image.find_imp(
                            launch.delegate_class,
                            "application:didFinishLaunchingWithOptions:",
                        ) {
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, launch.delegate, sel, launch.app, 0, 0);
                            return;
                        }
                        result = Some(true);
                    }
                    if result == Some(false) {
                        self.ui_finish(state, ret_pc);
                        return;
                    }
                    launch.stage = if self.ctx.image.has_scene_configurations {
                        UiStage::SceneConfig
                    } else {
                        UiStage::Appearance(0)
                    };
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::SceneConfig => {
                    if launch.scene == 0 {
                        if let Some(cls) = self.ctx.image.external_class("UIWindowScene") {
                            launch.scene = self.ctx.image.alloc_object(cls).unwrap_or(0);
                        }
                        if let Some(cls) = self.ctx.image.external_class("UISceneSession") {
                            launch.session = self.ctx.image.alloc_object(cls).unwrap_or(0);
                        }
                        if let Some(cls) = self.ctx.image.external_class("UISceneConnectionOptions")
                        {
                            launch.options = self.ctx.image.alloc_object(cls).unwrap_or(0);
                        }
                    }
                    if result.is_none() {
                        if let Some((imp, sel)) = self.ctx.image.find_imp(
                            launch.delegate_class,
                            "application:configurationForConnectingSceneSession:options:",
                        ) {
                            let (session, options) = (launch.session, launch.options);
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, launch.delegate, sel, session, options, 0);
                            return;
                        }
                    } else if raw_x0 != 0 {
                        // Returned UISceneConfiguration object: record
                        // its delegate class for the connect stage.
                        launch.config_obj = raw_x0;
                        let dc = self.ctx.image.config_delegate_class_of(raw_x0);
                        if dc != 0 {
                            launch.scene_delegate_class = dc;
                        }
                    }
                    launch.stage = UiStage::SceneConnect;
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::SceneConnect => {
                    if result.is_none() {
                        if launch.scene_delegate == 0 {
                            // Resolution order: configuration's
                            // delegateClass, manifest class name,
                            // then the app delegate itself when it
                            // implements the scene-delegate method.
                            let mut cls = launch.scene_delegate_class;
                            if cls == 0 {
                                cls = self
                                    .ctx
                                    .image
                                    .scene_delegate_class_name
                                    .clone()
                                    .map(|n| self.ctx.image.objc_class_by_name(&n))
                                    .unwrap_or(0);
                            }
                            let mut dlg = 0u64;
                            if cls != 0 {
                                launch.scene_delegate_class = cls;
                                dlg = self.ctx.image.alloc_object(cls).unwrap_or(0);
                            } else if self
                                .ctx
                                .image
                                .find_imp(
                                    launch.delegate_class,
                                    "scene:willConnectToSession:options:",
                                )
                                .is_some()
                            {
                                launch.scene_delegate_class = launch.delegate_class;
                                dlg = launch.delegate;
                            }
                            launch.scene_delegate = dlg;
                        }
                        if launch.scene_delegate != 0
                            && let Some((imp, sel)) = self.ctx.image.find_imp(
                                launch.scene_delegate_class,
                                "scene:willConnectToSession:options:",
                            )
                        {
                            let (dlg, scene, session, options) = (
                                launch.scene_delegate,
                                launch.scene,
                                launch.session,
                                launch.options,
                            );
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, dlg, sel, scene, session, options);
                            return;
                        }
                    }
                    launch.stage = UiStage::Appearance(0);
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::Appearance(step) => {
                    if result.is_some() {
                        launch.stage = UiStage::Appearance(step + 1);
                        self.ui_launch = Some(launch);
                        result = None;
                        continue;
                    }
                    if launch.appeared || step >= 3 {
                        launch.stage = UiStage::Pump;
                        self.ui_launch = Some(launch);
                        continue;
                    }
                    let Some(root) = self.ctx.image.key_window_root() else {
                        launch.stage = UiStage::Pump;
                        self.ui_launch = Some(launch);
                        continue;
                    };
                    let selname =
                        ["viewDidLoad", "viewWillAppear:", "viewDidAppear:"][step as usize];
                    let root_class = self.ctx.image.memory.read_u64(root).unwrap_or(0);
                    if let Some((imp, sel)) = self.ctx.image.find_imp(root_class, selname) {
                        self.ui_launch = Some(launch);
                        self.ui_jump(state, imp, root, sel, 0, 0, 0);
                        return;
                    }
                    launch.stage = UiStage::Appearance(step + 1);
                    self.ui_launch = Some(launch);
                }
                UiStage::Pump => {
                    if self.ui_pump_once(state) {
                        return;
                    }
                    if let Some(next) = self.ctx.image.next_due_media_time() {
                        self.ctx.image.advance_media_clock(next);
                        self.ui_launch = Some(launch);
                        continue;
                    }
                    launch.idle_turns += 1;
                    let idle = launch.idle_turns;
                    self.ui_launch = Some(launch);
                    if self.config.ui_persistent {
                        // Interactive: block briefly on the host
                        // window (no busy-wait) until it closes;
                        // UIApplicationMain never returns otherwise.
                        if crate::window::pump_slice(0.016) {
                            self.ui_finish(state, ret_pc);
                            return;
                        }
                        continue;
                    }
                    if self.config.pump.is_some() {
                        if let Some(pump) = self.config.pump {
                            pump();
                        }
                        if !crate::window::window_shown() || idle > 40 {
                            self.ui_finish(state, ret_pc);
                            return;
                        }
                        continue;
                    }
                    self.ui_finish(state, ret_pc);
                    return;
                }
            }
        }
        self.ui_finish(state, ret_pc);
    }
}
