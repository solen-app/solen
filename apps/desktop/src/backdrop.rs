//! 窗口的动态背景：日冕（着色器、各状态的样子与过渡见 solen-scene）。
//!
//! 后台线程按最新参数用 GPU 画一帧、读回成图。界面在圆盘移动时随窗口刷新，其余时间每隔 [`FRAME`] 送参数、
//! 取图并铺在窗口最底层（[`layer`]）。圆盘在布局时上报位置与状态（[`report_disc`]），下一次送参数时用。
//!
//! 圆盘也由着色器画（亮边与盘里的底色），界面只放盘里的读数：读数放在铺着的这一帧里日冕的圆心（[`shown_disc`]），
//! 日冕在两处之间滑动时读数跟着走。还没有图或背景已停时界面自己画盘底（[`disc_floor`]）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use gpui_kit::{
    App, Bounds, Corners, Global, IntoElement, Pixels, Point, RenderImage, Size, Styled as _,
    canvas, fill, linear_color_stop, linear_gradient, px,
};
use solen_scene::{Mode, Motion, Params, Renderer, Target, Theme};

use crate::theme;

/// 圆盘停稳后只需更新光效，约每秒 30 帧。
pub const FRAME: Duration = Duration::from_millis(33);
/// 背景每个逻辑点画几个像素，高分屏上由界面放大铺满：背景都是柔和的光，开销与像素数成正比（每帧整张图要上传给
/// 界面），按屏幕的像素画在 2 倍屏上要多花 4 倍。
const DETAIL: f32 = 1.;
/// 两次送参数之间最多算多长：窗口卡住之后回来，光芒与过渡不一下跳一大截。
const MAX_STEP: Duration = Duration::from_millis(100);
/// 送出的参数多久还没画出来，就当 GPU 用不了：取适配器、建设备与驱动的其他调用卡住时没有期限，画一帧正常时在几十
/// 毫秒内。
const STALL: Duration = Duration::from_secs(10);

/// 背景停了的原因：检测到软件渲染主动降级、建不起 GPU 渲染器、画某一帧时 GPU 出错，或渲染线程卡住。
/// 停了之后这个进程里的窗口都用纯色底，重开窗口也不再试；原因只报一次。
#[derive(Debug, Clone)]
pub struct Stopped {
    pub reason: String,
    /// 为真表示适配器是软件渲染（虚拟机 / 远程桌面），属预期降级而非 GPU 故障
    pub software: bool,
}

/// 背景的渲染线程与交接：整个进程只有一个，第一次打开主窗口时起，之后的主窗口接着用。它只在渲染器出错时退出，
/// 否则随进程结束；卡在驱动里时一直卡着，背景随之因 [`STALL`] 停掉，也不会再起第二个。
static RENDERER: OnceLock<Arc<Shared>> = OnceLock::new();
/// 背景停了的原因已经报过。
static TOLD: AtomicBool = AtomicBool::new(false);

/// 渲染线程是否运行、降级或停用的结构化摘要（供诊断包写入 `environment.json`）。
pub fn renderer_summary() -> solen_app::RendererSummary {
    let Some(shared) = RENDERER.get() else {
        return solen_app::RendererSummary {
            status: "not-started".to_owned(),
            software: false,
            detail: None,
        };
    };
    let state = shared.lock();
    match &state.failed {
        Some(Stopped {
            reason,
            software: true,
        }) => solen_app::RendererSummary {
            status: "software-fallback".to_owned(),
            software: true,
            detail: Some(reason.clone()),
        },
        Some(Stopped {
            reason,
            software: false,
        }) => solen_app::RendererSummary {
            status: "stopped".to_owned(),
            software: false,
            detail: Some(reason.clone()),
        },
        None => solen_app::RendererSummary {
            status: "gpu".to_owned(),
            software: false,
            detail: None,
        },
    }
}

/// 窗口的动态背景：动画走到哪、送参数与取图。由主窗口的视图持有；释放时撤掉还没画的一帧。
pub struct Backdrop {
    shared: Arc<Shared>,
    /// 上次送参数的时刻
    last_tick: Instant,
    /// 送出、还没画出的参数已经等了多久（按每次送参数的间隔累计，每次最多算 [`MAX_STEP`]：电脑睡眠的时长不算进去）；
    /// 都画出了时为 None
    waiting: Option<Duration>,
    /// 日冕此刻的样子：向报上来的圆盘与状态滑过去，页面上没有圆盘时留在原处熄灭
    motion: Motion,
    /// 最近送出去的参数：没变就不再送，静止时不重画
    sent: Option<Params>,
    /// 已停：不再送参数、不再取图
    stopped: bool,
}

/// 界面与渲染线程之间交接的东西。
struct Shared {
    state: Mutex<State>,
    /// 有新参数时通知渲染线程
    wake: Condvar,
}

#[derive(Default)]
struct State {
    /// 等着画的一帧；渲染线程取走后为 None，界面送新的时覆盖没画的
    wanted: Option<Job>,
    /// 渲染线程正在画一帧
    rendering: bool,
    /// 画好、界面还没取走的一帧（只留最新的）；画面超出 GPU 允许的边长、这一帧没画时为 `Some(None)`
    finished: Option<Option<Painted>>,
    /// 背景停了的原因：渲染器出错（此后渲染线程已退出），或界面判定它卡住了。设了就不再清掉
    failed: Option<Stopped>,
}

/// 一帧的参数与画它时窗口的大小（逻辑点）。
struct Job {
    params: Params,
    size: Size<Pixels>,
}

/// 画好的一帧。
struct Painted {
    image: Arc<RenderImage>,
    size: Size<Pixels>,
    /// 这一帧里日冕的圆心（窗口坐标）与半径（逻辑点）
    disc: (Point<Pixels>, f32),
}

/// 日冕从哪个圆放出：圆心（窗口坐标）、半径（逻辑点，日冕的亮边贴着它）与它代表的状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Disc {
    pub center: Point<Pixels>,
    pub radius: f32,
    pub mode: Mode,
}

/// 窗口这一帧的大小、每点几个像素、是不是在前台。
#[derive(Debug, Clone, Copy, PartialEq)]
struct Viewport {
    size: Size<Pixels>,
    scale: f32,
    active: bool,
}

/// 布局时报上来的圆盘与铺在底下的图：圆盘在布局时没有主窗口视图可找，经它交接。主窗口打开时重置。
#[derive(Default)]
struct Board {
    /// 最近一帧布局时报上来的圆盘；每帧开始时清空，页面上没有圆盘时为 None
    disc: Option<Disc>,
    /// 上一帧窗口的大小；还没画过一帧时为 None
    viewport: Option<Viewport>,
    /// 铺在底下的图；还没有图或背景已停时为 None
    shown: Option<Painted>,
    /// 上一帧画出去的图：换了图之后从图集里移除它
    painted: Option<Arc<RenderImage>>,
}

impl Global for Board {}

impl Backdrop {
    /// 接上进程的渲染线程（第一次时起它，在线程里建 GPU 渲染器，建不起时 [`Backdrop::tick`] 报出原因），撤掉上一个
    /// 窗口留下的帧，重置布局的交接。
    pub fn new(cx: &mut App) -> Backdrop {
        cx.set_global(Board::default());
        let shared = RENDERER
            .get_or_init(|| {
                let shared = Arc::new(Shared {
                    state: Mutex::new(State::default()),
                    wake: Condvar::new(),
                });
                // 不等它结束：它归进程所有（见 RENDERER）
                let _detached = std::thread::Builder::new()
                    .name("backdrop".to_owned())
                    .spawn({
                        let shared = shared.clone();
                        move || work(&shared)
                    })
                    .expect("起一个线程只在系统资源耗尽时失败");
                shared
            })
            .clone();
        {
            let mut state = shared.lock();
            state.wanted = None;
            state.finished = None;
        }
        Backdrop {
            shared,
            last_tick: Instant::now(),
            waiting: None,
            motion: Motion::new(),
            sent: None,
            stopped: false,
        }
    }

    /// 关闭窗口后重开时，渲染器可能已经停用且报过原因。
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// 窗口收起到托盘时暂停背景渲染并清除待画帧，避免隐藏期间持续以 30 FPS 分配像素缓冲与触发 GPU 读回。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub fn set_suspended(&mut self, suspended: bool, cx: &mut App) {
        if suspended {
            let mut state = self.shared.lock();
            state.wanted = None;
            state.finished = None;
            drop(state);
            self.waiting = None;
            if let Some(viewport) = &mut cx.global_mut::<Board>().viewport {
                viewport.active = false;
            }
        } else {
            self.last_tick = Instant::now();
        }
    }

    /// 渲染线程异步交回图片，取到终点那一帧再降频。
    pub fn moving(&self, cx: &App) -> bool {
        self.motion.moving()
            || matches!((&self.sent, shown_disc(cx)), (Some(sent), Some((center, radius)))
                if sent.corona.center != [f32::from(center.x), f32::from(center.y)]
                    || sent.corona.radius != radius)
    }

    /// 走一步动画、按最近一帧的布局送参数、取走画好的图。返回是否换了图（要重画窗口）；背景停了时返回原因，只返回
    /// 这一次，此后什么也不做。
    pub fn tick(&mut self, cx: &mut App) -> Result<bool, Stopped> {
        if self.stopped {
            return Ok(false);
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_tick).min(MAX_STEP);
        self.last_tick = now;
        let reduce_motion = cx.reduce_motion();
        let board = cx.global_mut::<Board>();
        let (finished, failed) = {
            let mut state = self.shared.lock();
            let finished = state.finished.take();
            if finished.is_some() {
                // 画出了一帧；后面还在画或排着一帧时从现在起等它
                self.waiting =
                    (state.rendering || state.wanted.is_some()).then_some(Duration::ZERO);
            } else if let Some(waited) = &mut self.waiting {
                *waited += elapsed;
                if *waited > STALL && state.failed.is_none() {
                    state.failed = Some(Stopped {
                        reason: tr_format!(
                            "GPU {} 秒没有画出一帧",
                            "GPU {} 秒沒有畫出一幀",
                            "No frame from the GPU in {} s",
                            STALL.as_secs()
                        ),
                        software: false,
                    });
                }
            }
            (finished, state.failed.clone())
        };
        if let Some(stopped) = failed {
            self.stopped = true;
            board.shown = None;
            return if TOLD.swap(true, Ordering::Relaxed) {
                Ok(true)
            } else {
                Err(stopped)
            };
        }
        let changed = match finished {
            Some(painted) => {
                board.shown = painted;
                true
            }
            None => false,
        };
        let Some(viewport) = board.viewport else {
            return Ok(changed);
        };
        let disc = board.disc;
        if viewport.size.width <= px(0.) || viewport.size.height <= px(0.) {
            return Ok(changed);
        }
        let target = disc.map(|disc| Target {
            center: [f32::from(disc.center.x), f32::from(disc.center.y)],
            radius: disc.radius,
            mode: disc.mode,
        });
        let still = !viewport.active || reduce_motion;
        let scale = DETAIL.min(viewport.scale);
        let width = (f32::from(viewport.size.width) * scale).round() as u32;
        let height = (f32::from(viewport.size.height) * scale).round() as u32;
        if let (Some(last), Some(target)) = (&self.sent, &target)
            && (last.width, last.height, last.scale) != (width, height, scale)
        {
            self.motion.align(target);
        }
        self.motion.step(target.as_ref(), theme(), elapsed, still);
        // 还没有报过圆盘：没有要画的
        let Some(corona) = self.motion.corona() else {
            return Ok(changed);
        };
        let params = Params {
            width,
            height,
            scale,
            corona,
            ground: srgb(theme::bg()),
        };
        if self.sent != Some(params) {
            self.sent = Some(params);
            self.waiting.get_or_insert(Duration::ZERO);
            let mut state = self.shared.lock();
            state.wanted = Some(Job {
                params,
                size: viewport.size,
            });
            self.shared.wake.notify_one();
        }
        Ok(changed)
    }
}

impl Drop for Backdrop {
    /// 窗口关了：还没画的一帧不画了。
    fn drop(&mut self) {
        self.shared.lock().wanted = None;
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("拿着这把锁时只做赋值与取值，不会 panic")
    }
}

/// 渲染线程：建渲染器，等参数、画、交回，直到出错。
fn work(shared: &Shared) {
    let mut renderer = match Renderer::new() {
        Ok(renderer) => renderer,
        Err(solen_scene::Error::SoftwareAdapter(name)) => {
            shared.lock().failed = Some(Stopped {
                reason: name,
                software: true,
            });
            return;
        }
        Err(error) => {
            shared.lock().failed = Some(Stopped {
                reason: error.to_string(),
                software: false,
            });
            return;
        }
    };
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if let Some(job) = state.wanted.take() {
                    state.rendering = true;
                    break job;
                }
                state = shared
                    .wake
                    .wait(state)
                    .expect("拿着这把锁时只做赋值与取值，不会 panic");
            }
        };
        let corona = job.params.corona;
        let disc = (
            Point::new(px(corona.center[0]), px(corona.center[1])),
            corona.radius,
        );
        let painted = match renderer.render(&job.params) {
            Ok(frame) => {
                let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)
                    .expect("渲染器交回的像素正好是宽乘高乘 4 字节");
                Ok(Some(Painted {
                    image: Arc::new(RenderImage::new([image::Frame::new(buffer)])),
                    size: job.size,
                    disc,
                }))
            }
            // 窗口比 GPU 允许的纹理边长还大：这一帧不画，窗口改小后照常
            Err(solen_scene::Error::Size { .. }) => Ok(None),
            Err(error) => Err(error.to_string()),
        };
        let mut state = shared.lock();
        state.rendering = false;
        match painted {
            Ok(painted) => state.finished = Some(painted),
            Err(reason) => {
                state.failed.get_or_insert(Stopped {
                    reason,
                    software: false,
                });
                return;
            }
        }
    }
}

/// 当前主题：日冕的光随它换。
fn theme() -> Theme {
    match theme::current() {
        theme::Theme::Eclipse => Theme::Eclipse,
        theme::Theme::BloodMoon => Theme::BloodMoon,
    }
}

fn srgb(color: gpui_kit::Hsla) -> [f32; 3] {
    let rgba = color.to_rgb();
    [rgba.r, rgba.g, rgba.b]
}

/// 窗口最底层：铺上最新的一帧（按它的逻辑大小从左上角铺，窗口刚改大小时露出的部分是窗口底色）。它在圆盘
/// 之前布局，借这一步清掉上一帧报上来的圆盘。
pub fn layer() -> impl IntoElement {
    canvas(
        |bounds, window, cx| {
            let board = cx.global_mut::<Board>();
            board.disc = None;
            board.viewport = Some(Viewport {
                size: bounds.size,
                scale: window.scale_factor(),
                active: window.is_window_active(),
            });
        },
        |bounds, (), window, cx| {
            let board = cx.global_mut::<Board>();
            let shown = board
                .shown
                .as_ref()
                .map(|shown| (shown.image.clone(), shown.size));
            let stale = board.painted.take_if(|painted| {
                shown
                    .as_ref()
                    .is_none_or(|(image, _)| !Arc::ptr_eq(painted, image))
            });
            board.painted = shown.as_ref().map(|(image, _)| image.clone());
            if let Some(stale) = stale {
                window
                    .drop_image(stale)
                    .expect("从图集里移除图片只改内存里的表，不会失败");
            }
            if let Some((image, size)) = shown {
                let bounds = Bounds::new(bounds.origin, size);
                // 界面的图集放不下（图比界面的 GPU 允许的最大纹理还大，或分配不到显存）：这一帧不铺，窗口改小后照常
                if window
                    .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                    .is_err()
                {
                    cx.global_mut::<Board>().shown = None;
                }
            } else {
                // 尚未出图或软件渲染回退时绘制零动画开销的静态主题柔和深色渐变背景，避免整窗只剩死黑纯色块。
                window.paint_quad(fill(
                    bounds,
                    linear_gradient(
                        135.,
                        linear_color_stop(theme::alpha(theme::deep(), 0.14), 0.),
                        linear_color_stop(theme::alpha(theme::bg(), 0.0), 0.58),
                    ),
                ));
                window.paint_quad(fill(
                    bounds,
                    linear_gradient(
                        315.,
                        linear_color_stop(theme::alpha(theme::accent(), 0.08), 0.),
                        linear_color_stop(theme::alpha(theme::bg(), 0.0), 0.52),
                    ),
                ));
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// 圆盘在布局时报上日冕从哪个圆放出、代表什么状态。
pub fn report_disc(disc: Disc, cx: &mut App) {
    cx.global_mut::<Board>().disc = Some(disc);
}

/// 铺着的这一帧里日冕的圆心（窗口坐标）与半径：盘里的读数放在这里，日冕滑动时跟着走。还没有图或背景已停时为
/// None（读数放在报上去的位置，盘底见 [`disc_floor`]）。
pub fn shown_disc(cx: &App) -> Option<(Point<Pixels>, f32)> {
    cx.global::<Board>().shown.as_ref().map(|shown| shown.disc)
}

/// 圆盘的底：铺着背景的图时什么也不画（圆盘在图里，跟着日冕滑动）；还没有图或背景已停时在所在的位置画带静态暗月
/// 光晕层次的深色圆盘与主题色细环（零动画开销，随日蚀/血月主题切换）。
pub fn disc_floor() -> impl IntoElement {
    canvas(
        |_, _, _| {},
        |bounds, (), window, cx| {
            if cx.global::<Board>().shown.is_some() {
                return;
            }
            let expand = |pad: f32| {
                let p = px(pad);
                Bounds::new(
                    Point::new(bounds.origin.x - p, bounds.origin.y - p),
                    Size::new(bounds.size.width + p * 2., bounds.size.height + p * 2.),
                )
            };
            let outer_halo = expand(26.);
            let outer_radius = outer_halo.size.width.min(outer_halo.size.height) / 2.;
            window.paint_quad(
                fill(outer_halo, theme::alpha(theme::deep(), 0.14)).corner_radii(outer_radius),
            );
            let inner_halo = expand(10.);
            let inner_radius = inner_halo.size.width.min(inner_halo.size.height) / 2.;
            window.paint_quad(
                fill(inner_halo, theme::alpha(theme::accent(), 0.12)).corner_radii(inner_radius),
            );
            let radius = bounds.size.width.min(bounds.size.height) / 2.;
            window.paint_quad(
                fill(bounds, theme::moon())
                    .corner_radii(radius)
                    .border_widths(px(1.2))
                    .border_color(theme::alpha(theme::accent(), 0.42)),
            );
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}
