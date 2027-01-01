use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

pub(crate) struct Icon {
    pub id: &'static str,
    source: &'static str,
    shapes: [&'static str; 2],
    pub label: &'static str,
    keywords: &'static str,
}

macro_rules! icon {
    ($id:literal, $source:literal, $shape:ident, $label:literal, $keywords:literal) => {
        Icon {
            id: $id,
            source: $source,
            shapes: [
                phosphor_svgs::style::regular::$shape,
                phosphor_svgs::style::fill::$shape,
            ],
            label: $label,
            keywords: $keywords,
        }
    };
}

impl Icon {
    pub fn matches(&self, query: &str) -> bool {
        let label = self.label.to_ascii_lowercase();
        query.split_whitespace().all(|term| {
            label.contains(term) || self.source.contains(term) || self.keywords.contains(term)
        })
    }

    pub fn class(&self) -> String {
        format!("folder-icon-{}", self.id)
    }
}

pub(crate) struct Group {
    pub label: &'static str,
    pub icons: &'static [Icon],
    colors: [&'static str; 3],
}

impl Group {
    pub fn matches(&self, query: &str) -> bool {
        self.icons.iter().any(|icon| icon.matches(query))
    }
}

#[rustfmt::skip]
pub(crate) const GROUPS: &[Group] = &[
    Group {
        label: "Files & work",
        colors: ["#ffdd83", "#f0ad44", "#ae6529"],
        icons: &[
            icon!("projects", "puzzle-piece", PUZZLE_PIECE, "Projects", "puzzle 项目 拼图"),
            icon!("work", "briefcase", BRIEFCASE, "Work", "office business 工作 办公 公文包"),
            icon!("documents", "file-text", FILE_TEXT, "Documents", "files text 文档 文件 文本"),
            icon!("notes", "note-pencil", NOTE_PENCIL, "Notes", "writing pencil 笔记 备忘 写作"),
            icon!("books", "books", BOOKS, "Books", "library reading 图书 阅读 书籍"),
            icon!("calendar", "calendar", CALENDAR, "Calendar", "schedule date 日历 日期 行程"),
            icon!("tasks", "list-checks", LIST_CHECKS, "Task list", "tasks todo checklist 任务 待办 清单"),
            icon!("favorites", "star", STAR, "Favorites", "bookmark rating 收藏 星标 星星"),
            icon!("shared", "users-three", USERS_THREE, "Shared", "people team collaboration 共享 分享 用户 团队 人员"),
            icon!("mail", "envelope", ENVELOPE, "Mail", "email inbox 邮件 信封 邮箱"),
        ],
    },
    Group {
        label: "Media & design",
        colors: ["#fcb7ef", "#c979dd", "#844da8"],
        icons: &[
            icon!("photos", "camera", CAMERA, "Photos", "images pictures album 照片 摄影 相机 相册 图片"),
            icon!("images", "image", IMAGE, "Images", "picture landscape wallpaper 图片 图像 壁纸"),
            icon!("music", "music-notes", MUSIC_NOTES, "Music", "audio songs 音乐 歌曲 音频 音符"),
            icon!("videos", "film-slate", FILM_SLATE, "Videos", "movie cinema 视频 电影 影片"),
            icon!("headphones", "headphones", HEADPHONES, "Headphones", "audio podcast 耳机 播客 音频"),
            icon!("design", "palette", PALETTE, "Design", "art paint 创作 设计 绘画 调色板"),
            icon!("presentation", "presentation-chart", PRESENTATION_CHART, "Presentation", "slides chart 演示 幻灯片 图表"),
            icon!("games", "game-controller", GAME_CONTROLLER, "Games", "controller 游戏 手柄"),
        ],
    },
    Group {
        label: "Storage & transfers",
        colors: ["#87e7ff", "#429fd5", "#3165ba"],
        icons: &[
            icon!("archive", "archive", ARCHIVE, "Archive", "zip compressed 归档 压缩 存档"),
            icon!("downloads", "download-simple", DOWNLOAD_SIMPLE, "Download", "downloads receive 下载 接收"),
            icon!("uploads", "upload-simple", UPLOAD_SIMPLE, "Upload", "uploads send 上传 发送"),
            icon!("cloud", "cloud", CLOUD, "Cloud", "sync cloud storage 云 云端 云盘 同步"),
            icon!("backups", "floppy-disk", FLOPPY_DISK, "Backups", "restore save 备份 恢复 软盘"),
            icon!("data", "database", DATABASE, "Data", "sql database 数据 数据库"),
            icon!("drive", "hard-drive", HARD_DRIVE, "Drive", "disk storage 磁盘 硬盘 存储"),
            icon!("package", "package", PACKAGE, "Package", "box bundle 包裹 软件包 纸箱"),
        ],
    },
    Group {
        label: "Development & systems",
        colors: ["#a5f4d8", "#47bcae", "#1c7d85"],
        icons: &[
            icon!("code", "code", CODE, "Code", "source programming 代码 源码 编程 开发"),
            icon!("terminal", "terminal-window", TERMINAL_WINDOW, "Terminal", "ssh shell command 终端 命令行"),
            icon!("server", "hard-drives", HARD_DRIVES, "Server", "host machine rack 主机 服务器"),
            icon!("network", "globe", GLOBE, "Network", "internet web globe 网络 互联网 地球"),
            icon!("tools", "wrench", WRENCH, "Tools", "repair utilities 工具 扳手 维修"),
            icon!("settings", "gear", GEAR, "Settings", "configuration preferences 设置 配置 齿轮"),
            icon!("security", "lock-key", LOCK_KEY, "Security", "lock private safe 安全 私密 锁"),
            icon!("key", "key", KEY, "Key", "credentials token 密钥 钥匙 凭据"),
            icon!("logs", "clipboard-text", CLIPBOARD_TEXT, "Logs", "history records reports 日志 记录 报告"),
            icon!("bug", "bug", BUG, "Bug", "debug issue defect 调试 缺陷 虫子"),
            icon!("link", "link-simple", LINK_SIMPLE, "Link", "alias url 链接 快捷方式 替身"),
        ],
    },
    Group {
        label: "Personal",
        colors: ["#ffc0a1", "#fb8a76", "#b64365"],
        icons: &[
            icon!("home", "house", HOUSE, "Home", "house 家 主页 主目录"),
            icon!("heart", "heart", HEART, "Heart", "love 爱心 心形"),
            icon!("pin", "map-pin", MAP_PIN, "Location", "map address 位置 地点 地图 地址"),
            icon!("travel", "airplane", AIRPLANE, "Travel", "flight travel 旅行 出行 飞机"),
            icon!("education", "graduation-cap", GRADUATION_CAP, "Education", "school study 学习 教育 学校"),
            icon!("plant", "plant", PLANT, "Plant", "nature gardening 植物 自然 园艺"),
            icon!("pets", "paw-print", PAW_PRINT, "Pets", "animals paw 宠物 动物 爪印"),
            icon!("shopping", "shopping-bag", SHOPPING_BAG, "Shopping", "bag purchases 购物 采购 袋子"),
        ],
    },
];

pub(crate) fn name(id: &str) -> &str {
    id.split_once(':').map_or(id, |(_, name)| name)
}

pub(crate) fn class(id: &str) -> Option<String> {
    GROUPS
        .iter()
        .flat_map(|group| group.icons)
        .find(|icon| icon.id == name(id))
        .map(Icon::class)
}

fn centered_mask(source: &str, svg: &str) -> String {
    // These Phosphor silhouettes share the same visual bounds in both weights.
    let (x, y) = match source {
        "puzzle-piece" => (-12, -8),
        "music-notes" => (-12, -4),
        "film-slate" => (-4, -8),
        "books" => (8, -4),
        "key" | "note-pencil" => (4, -4),
        "headphones" | "lock-key" => (0, -12),
        "briefcase" | "calendar" | "download-simple" | "upload-simple" => (0, -8),
        "camera" | "clipboard-text" | "house" | "palette" | "presentation-chart" | "star" => {
            (0, -4)
        }
        "graduation-cap" | "heart" | "plant" | "users-three" => (0, 8),
        _ => (0, 0),
    };
    let view_box = format!("{} {} 264 264", x - 4, y - 4);
    STANDARD.encode(svg.replace("0 0 256 256", &view_box))
}

pub(crate) fn css() -> String {
    let mut css = String::new();
    for group in GROUPS {
        let [light, middle, dark] = group.colors;
        for icon in group.icons {
            let [outline, filled] = icon.shapes;
            writeln!(
                css,
                ".{}{{--folder-icon-mask:url(\"data:image/svg+xml;base64,{}\");\
                 --folder-color-mask:url(\"data:image/svg+xml;base64,{}\");\
                 --folder-icon-colors:linear-gradient(145deg,{light},{middle} 48%,{dark})}}",
                icon.class(),
                centered_mask(icon.source, outline),
                centered_mask(icon.source, filled),
            )
            .unwrap();
        }
    }
    css
}
