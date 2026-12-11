//! Modelled UIApplicationMain delegate-launch lifecycle for
//! the reference interpreter.
//!
//! Extracted from cpu.rs in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns the interpreter side of the modelled UIKit launch:
//! resolving the delegate class from the Swift String pair in
//! x4/x5, allocating app/delegate objects, jumping to guest
//! IMPs through sentinel host frames, and advancing the launch
//! stage machine (UiLaunchState / FrameCompletion::UiStage)
//! as modelled returns arrive. The engine has its mirror in
//! the translator engine ui_launch module; shared guest-side state
//! lives in the loader.

use super::{FrameCompletion, HostCallFrame, Interpreter, UiAdvanceResult, UiBegin, UiLaunchState};

impl Interpreter {
    /// Start the delegate launch for `UIApplicationMain`: resolve the
    /// delegate class by the Swift String name in x4/x5, allocate the app
    /// and delegate objects, and jump to the guest IMP with a sentinel
    /// return address. Falls back to showing the window immediately when
    /// no delegate/IMP is found.
    pub(super) fn begin_ui_main(&mut self) -> UiBegin {
        // Delegate class name arrives as a Swift String pair in
        // x4/x5 (Swift 6.0.3 `_StringObject` layout).
        let Some(bytes) = self.image.decode_string_pair(self.x[4], self.x[5]) else {
            return UiBegin::ShowNow;
        };
        let Ok(name) = String::from_utf8(bytes) else {
            return UiBegin::ShowNow;
        };
        let Some(class_va) = self.image.lookup_class(&name) else {
            return UiBegin::ShowNow;
        };
        let Some(app_class) = self.image.external_class("UIApplication") else {
            return UiBegin::Failed;
        };
        let Some(app) = self.image.alloc_object(app_class) else {
            return UiBegin::Failed;
        };
        let Some(delegate) = self.image.alloc_object(class_va) else {
            return UiBegin::Failed;
        };
        self.image.note_uiapplication(app, delegate);
        let launch = UiLaunchState {
            stage: 0,
            appearance_step: 0,
            app,
            delegate,
            delegate_class: class_va,
            scene: 0,
            session: 0,
            scene_delegate: 0,
            scene_delegate_class: 0,
            options: 0,
            config_obj: 0,
            caller_lr: self.x[30],
            idle_turns: 0,
        };
        match self.ui_advance_interp(launch, None, 0) {
            UiAdvanceResult::Jumped => UiBegin::Jumped,
            UiAdvanceResult::Finished => UiBegin::ShowNow,
            UiAdvanceResult::WindowFailed => UiBegin::Failed,
        }
    }

    /// Push a lifecycle callback frame and jump to `imp` with the
    /// given argument registers (x2..x4 after self/sel).
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    fn ui_jump_interp(
        &mut self,
        launch: UiLaunchState,
        imp: u64,
        self_obj: u64,
        sel_va: u64,
        arg2: u64,
        arg3: u64,
        arg4: u64,
    ) {
        self.host_frames.push(HostCallFrame {
            saved_x: self.x,
            saved_sp: self.sp,
            saved_n: self.n,
            saved_z: self.z,
            saved_c: self.c,
            saved_v: self.v,
            saved_pc: launch.caller_lr,
            sentinel: 0,
            completion: FrameCompletion::UiStage(launch),
        });
        self.x[0] = self_obj;
        self.x[1] = sel_va;
        self.x[2] = arg2;
        self.x[3] = arg3;
        self.x[4] = arg4;
        self.x[30] = 0;
        self.pc = imp;
    }

    /// Finish the modelled launch with ShowWindow semantics.
    fn ui_finish_interp(&mut self, launch: UiLaunchState) -> UiAdvanceResult {
        self.x[0] = 0;
        self.pc = launch.caller_lr;
        crate::window::set_render_layers(self.image.flatten_visible());
        let shown = match &self.window {
            Some(config) => crate::window::show_window(config),
            None => false,
        };
        if shown {
            self.coop_active = true;
            self.coop_slices_left = match &self.window {
                Some(c) if c.smoke => 30,
                _ => -1,
            };
            UiAdvanceResult::Finished
        } else if self.window.is_some() {
            UiAdvanceResult::WindowFailed
        } else {
            UiAdvanceResult::Finished
        }
    }

    /// Interpreter mirror of the engine's UIApplicationMain stage
    /// machine (willFinish -> didFinish -> scene -> appearance ->
    /// bounded run-loop pump). `result` is the completed
    /// callback's Bool return, or None on stage entry.
    pub(super) fn ui_advance_interp(
        &mut self,
        mut launch: UiLaunchState,
        mut result: Option<bool>,
        raw_x0: u64,
    ) -> UiAdvanceResult {
        for _ in 0..128 {
            match launch.stage {
                0 => {
                    if result.is_none() {
                        if let Some((imp, sel)) = self.image.find_imp(
                            launch.delegate_class,
                            "application:willFinishLaunchingWithOptions:",
                        ) {
                            self.ui_jump_interp(
                                launch,
                                imp,
                                launch.delegate,
                                sel,
                                launch.app,
                                0,
                                0,
                            );
                            return UiAdvanceResult::Jumped;
                        }
                        result = Some(true);
                    }
                    if result == Some(false) {
                        return self.ui_finish_interp(launch);
                    }
                    launch.stage = 1;
                    result = None;
                }
                1 => {
                    if result.is_none() {
                        if let Some((imp, sel)) = self.image.find_imp(
                            launch.delegate_class,
                            "application:didFinishLaunchingWithOptions:",
                        ) {
                            self.ui_jump_interp(
                                launch,
                                imp,
                                launch.delegate,
                                sel,
                                launch.app,
                                0,
                                0,
                            );
                            return UiAdvanceResult::Jumped;
                        }
                        result = Some(true);
                    }
                    if result == Some(false) {
                        return self.ui_finish_interp(launch);
                    }
                    launch.stage = if self.image.has_scene_configurations {
                        2
                    } else {
                        4
                    };
                    result = None;
                }
                2 => {
                    if launch.scene == 0 {
                        if let Some(cls) = self.image.external_class("UIWindowScene") {
                            launch.scene = self.image.alloc_object(cls).unwrap_or(0);
                        }
                        if let Some(cls) = self.image.external_class("UISceneSession") {
                            launch.session = self.image.alloc_object(cls).unwrap_or(0);
                        }
                        if let Some(cls) = self.image.external_class("UISceneConnectionOptions") {
                            launch.options = self.image.alloc_object(cls).unwrap_or(0);
                        }
                    }
                    if result.is_none() {
                        if let Some((imp, sel)) = self.image.find_imp(
                            launch.delegate_class,
                            "application:configurationForConnectingSceneSession:options:",
                        ) {
                            let (session, options) = (launch.session, launch.options);
                            self.ui_jump_interp(
                                launch,
                                imp,
                                launch.delegate,
                                sel,
                                session,
                                options,
                                0,
                            );
                            return UiAdvanceResult::Jumped;
                        }
                    } else if raw_x0 != 0 {
                        launch.config_obj = raw_x0;
                        let dc = self.image.config_delegate_class_of(raw_x0);
                        if dc != 0 {
                            launch.scene_delegate_class = dc;
                        }
                    }
                    launch.stage = 3;
                    result = None;
                }
                3 => {
                    if result.is_none() {
                        if launch.scene_delegate == 0 {
                            let mut cls = launch.scene_delegate_class;
                            if cls == 0 {
                                cls = self
                                    .image
                                    .scene_delegate_class_name
                                    .clone()
                                    .map(|n| self.image.objc_class_by_name(&n))
                                    .unwrap_or(0);
                            }
                            let mut dlg = 0u64;
                            if cls != 0 {
                                launch.scene_delegate_class = cls;
                                dlg = self.image.alloc_object(cls).unwrap_or(0);
                            } else if self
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
                            && let Some((imp, sel)) = self.image.find_imp(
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
                            self.ui_jump_interp(launch, imp, dlg, sel, scene, session, options);
                            return UiAdvanceResult::Jumped;
                        }
                    }
                    launch.stage = 4;
                    launch.appearance_step = 0;
                    result = None;
                }
                4 => {
                    if result.is_some() {
                        launch.appearance_step += 1;
                        result = None;
                        continue;
                    }
                    if launch.appearance_step >= 3 {
                        launch.stage = 5;
                        continue;
                    }
                    let Some(root) = self.image.key_window_root() else {
                        launch.stage = 5;
                        continue;
                    };
                    let selname = ["viewDidLoad", "viewWillAppear:", "viewDidAppear:"]
                        [launch.appearance_step as usize];
                    let root_class = self.image.memory.read_u64(root).unwrap_or(0);
                    if let Some((imp, sel)) = self.image.find_imp(root_class, selname) {
                        self.ui_jump_interp(launch, imp, root, sel, 0, 0, 0);
                        return UiAdvanceResult::Jumped;
                    }
                    launch.appearance_step += 1;
                }
                _ => {
                    // Pump: one due unit of work per callback.
                    let now = self.image.ca_current_media_time();
                    if let Some((callback, info)) = self.image.due_timer(now) {
                        self.host_frames.push(HostCallFrame {
                            saved_x: self.x,
                            saved_sp: self.sp,
                            saved_n: self.n,
                            saved_z: self.z,
                            saved_c: self.c,
                            saved_v: self.v,
                            saved_pc: launch.caller_lr,
                            sentinel: 0,
                            completion: FrameCompletion::UiStage(launch),
                        });
                        self.x[0] = info;
                        self.x[30] = 0;
                        self.pc = callback;
                        return UiAdvanceResult::Jumped;
                    }
                    let main_inv = self
                        .image
                        .dispatch_pop_main_block()
                        .and_then(|b| self.image.block_invoke(b).map(|invoke| (b, invoke)));
                    if let Some((block, invoke)) = main_inv {
                        self.host_frames.push(HostCallFrame {
                            saved_x: self.x,
                            saved_sp: self.sp,
                            saved_n: self.n,
                            saved_z: self.z,
                            saved_c: self.c,
                            saved_v: self.v,
                            saved_pc: launch.caller_lr,
                            sentinel: 0,
                            completion: FrameCompletion::UiStage(launch),
                        });
                        self.x[0] = block;
                        self.x[30] = 0;
                        self.pc = invoke;
                        return UiAdvanceResult::Jumped;
                    }
                    if let Some(next) = self.image.next_due_media_time() {
                        self.image.advance_media_clock(next);
                        continue;
                    }
                    launch.idle_turns += 1;
                    if self.window.is_some() {
                        let persistent = self.window.as_ref().is_some_and(|c| !c.smoke);
                        if persistent {
                            if crate::window::pump_slice(0.016) {
                                return self.ui_finish_interp(launch);
                            }
                            continue;
                        }
                        crate::window::pump_nonblocking();
                        if !crate::window::window_shown() || launch.idle_turns > 40 {
                            return self.ui_finish_interp(launch);
                        }
                        continue;
                    }
                    return self.ui_finish_interp(launch);
                }
            }
        }
        self.ui_finish_interp(launch)
    }
}
