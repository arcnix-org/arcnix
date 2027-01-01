//! One Glory component tree for the desktop PDF host and isolated Office windows.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use glory::prelude::*;
use glory::ui::{button, col, input, row, select, text};
use phosphor_svgs::style::regular as icon;

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Pdf,
    Reader(&'static str, bool),
    Writer(bool),
}

type Group = (&'static str, &'static str, &'static [&'static str]);
impl Mode {
    fn menus(self) -> Vec<Group> {
        match self {
            Self::Pdf => vec![
                ("File", "文件", &["open", "save", "save_as"]),
                (
                    "Edit",
                    "编辑",
                    &["undo", "redo", "select", "highlight", "text"],
                ),
                (
                    "View",
                    "视图",
                    &["zoom_in", "zoom_out", "fit", "width", "fullscreen"],
                ),
                (
                    "Page",
                    "页面",
                    &[
                        "previous", "next", "left", "right", "earlier", "later", "delete",
                    ],
                ),
            ],
            Self::Writer(remote) => vec![
                (
                    "File",
                    "文件",
                    if remote {
                        &["open", "upload", "print", "reading"]
                    } else {
                        &["open", "save", "save_as", "print", "reading"]
                    },
                ),
                ("Edit", "编辑", &["undo", "redo", "find"]),
                (
                    "Format",
                    "格式",
                    &["bold", "italic", "paragraph", "heading1", "heading2"],
                ),
            ],
            Self::Reader(kind, editable) => {
                let mut menus: Vec<Group> = vec![
                    ("File", "文件", &["open", "print"]),
                    (
                        "Edit",
                        "编辑",
                        if editable {
                            &["edit", "find"]
                        } else {
                            &["find"]
                        },
                    ),
                    ("View", "视图", &["zoom_in", "zoom_out", "actual", "width"]),
                ];
                if kind != "writer" {
                    menus.push(("Go", "转到", &["previous", "next"]));
                }
                menus
            }
        }
    }
    fn tools(self) -> Vec<&'static [&'static str]> {
        match self {
            Self::Pdf => vec![
                &["open", "save", "save_as"],
                &["undo", "redo"],
                &["select", "highlight", "text"],
                &["left", "right", "earlier", "later", "delete"],
                &["fit", "width"],
            ],
            Self::Writer(remote) => vec![
                if remote {
                    &["upload", "print", "reading"]
                } else {
                    &["save", "save_as", "print", "reading"]
                },
                &["undo", "redo", "find"],
                &["styles", "bold", "italic"],
            ],
            Self::Reader(kind, editable) => {
                let mut items: Vec<&[&str]> = vec![if editable {
                    &["open", "edit", "print", "find"]
                } else {
                    &["open", "print", "find"]
                }];
                if kind != "writer" {
                    items.push(&["previous", "pages", "next"]);
                }
                items.push(&["zoom_out", "scale", "zoom_in", "actual", "width"]);
                items
            }
        }
    }
}

fn caption(id: &str, zh: bool, pdf: bool) -> &'static str {
    let (en, cn) = match id {
        "open" if pdf => ("Open Office document", "打开 Office 文档"),
        "open" => ("Open…", "打开…"),
        "save" => ("Save", "保存"),
        "save_as" => ("Save as…", "另存为…"),
        "upload" => ("Save to server", "保存到服务器"),
        "previous" if pdf => ("Previous page", "上一页"),
        "next" if pdf => ("Next page", "下一页"),
        "previous" => ("Previous", "上一项"),
        "next" => ("Next", "下一项"),
        "undo" => ("Undo", "撤销"),
        "redo" => ("Redo", "重做"),
        "left" => ("Rotate left", "向左旋转"),
        "right" => ("Rotate right", "向右旋转"),
        "earlier" => ("Move earlier", "前移一页"),
        "later" => ("Move later", "后移一页"),
        "delete" => ("Delete page", "删除页面"),
        "select" => ("Select text", "选择文字"),
        "highlight" => ("Highlight", "高亮"),
        "text" => ("Add text", "添加文字"),
        "fit" => ("Fit page", "适应整页"),
        "width" => ("Fit width", "适应宽度"),
        "zoom_in" => ("Zoom in", "放大"),
        "zoom_out" => ("Zoom out", "缩小"),
        "fullscreen" => ("Toggle fullscreen", "切换全屏"),
        "actual" => ("Actual size", "实际大小"),
        "edit" => ("Edit Word document", "编辑 Word 文档"),
        "print" => ("Print…", "打印…"),
        "reading" => ("Return to reading", "返回阅读"),
        "find" => ("Find…", "查找…"),
        "bold" => ("Bold", "加粗"),
        "italic" => ("Italic", "斜体"),
        "paragraph" => ("Normal text", "正文"),
        "heading1" => ("Heading 1", "标题 1"),
        "heading2" => ("Heading 2", "标题 2"),
        _ => unreachable!("unknown Office command {id}"),
    };
    if zh { cn } else { en }
}

pub(crate) fn command_bar(mode: Mode, zh: bool) -> impl Widget {
    let pdf = matches!(mode, Mode::Pdf);
    let menus = mode
        .menus()
        .into_iter()
        .map(|(en, cn, keys)| {
            let items = keys
                .iter()
                .map(|id| {
                    button()
                        .class(format!("office-item cmd-{id}"))
                        .label(caption(id, zh, pdf))
                })
                .collect::<Vec<_>>();
            col().class("office-menu").fill((
                button()
                    .class("office-menu-trigger")
                    .label(if zh { cn } else { en }),
                col().class("office-menu-popup").fill(items),
            ))
        })
        .collect::<Vec<_>>();
    let tools = mode
        .tools()
        .into_iter()
        .map(|keys| {
            let mut group = row().class("office-tool-group");
            for &id in keys {
                group = match id {
                    "styles" | "pages" => group.fill(select().class(format!("office-{id}"))),
                    "scale" => group.fill(text().class("office-scale").content("100%")),
                    _ => {
                        let mut class = format!("office-tool cmd-{id}");
                        if pdf {
                            class.push_str(&format!(
                                " pdf-{}",
                                if id == "save_as" { "copy" } else { id }
                            ));
                        }
                        group.fill(button().class(class).label(caption(id, zh, pdf)))
                    }
                }
            }
            group
        })
        .collect::<Vec<_>>();
    col().class("office-command-bar").fill((
        row().class("office-menubar").fill(menus),
        row().class("office-toolbar").fill(tools),
    ))
}

// SSR keeps document content, print styling and selection inside its isolated WebView.
pub(super) fn document_ui(mode: Mode, zh: bool) -> anyhow::Result<String> {
    let search = row().class("office-find").fill((
        input().class("office-query"),
        text().class("office-count"),
        button()
            .class("office-prev-match")
            .label(if zh { "上一处" } else { "Previous match" }),
        button()
            .class("office-next-match")
            .label(if zh { "下一处" } else { "Next match" }),
        button()
            .class("office-close-find")
            .label(if zh { "关闭" } else { "Close" }),
    ));
    let mut page = col()
        .class("office-document")
        .fill((command_bar(mode, zh), search));
    if matches!(mode, Mode::Writer(_)) {
        page = page.fill((
            row().class("office-discard").fill((
                text().content(if zh {
                    "放弃未保存的修改？"
                } else {
                    "Discard unsaved changes?"
                }),
                button().class("office-keep").label(if zh {
                    "继续编辑"
                } else {
                    "Keep editing"
                }),
                button().class("office-abandon").label(if zh {
                    "放弃修改"
                } else {
                    "Discard changes"
                }),
            )),
            text().class("office-message"),
            col()
                .class("office-stage")
                .fill(col().class("writer-page").fill(col().class("writer-body"))),
        ));
    } else {
        page = page.fill(
            col()
                .class("office-stage")
                .fill(col().class("reader-paper")),
        );
    }
    glory::ssr::render(page).map_err(|e| anyhow::anyhow!("{e}"))
}

pub(crate) fn css() -> String {
    use std::fmt::Write;
    let mut css = String::from(include_str!("../../assets/office-controls.css"));
    for (id, svg) in [
        ("open", icon::FOLDER_OPEN),
        ("save", icon::FLOPPY_DISK),
        ("save_as", icon::FLOPPY_DISK_BACK),
        ("undo", icon::ARROW_BEND_UP_LEFT),
        ("redo", icon::ARROW_BEND_UP_RIGHT),
        ("select", icon::CURSOR),
        ("highlight", icon::HIGHLIGHTER),
        ("text", icon::TEXT_T),
        ("left", icon::ARROW_COUNTER_CLOCKWISE),
        ("right", icon::ARROW_CLOCKWISE),
        ("earlier", icon::ARROW_LINE_UP),
        ("later", icon::ARROW_LINE_DOWN),
        ("delete", icon::TRASH),
        ("fit", icon::FRAME_CORNERS),
        ("width", icon::ARROWS_HORIZONTAL),
        ("zoom_out", icon::MAGNIFYING_GLASS_MINUS),
        ("zoom_in", icon::MAGNIFYING_GLASS_PLUS),
        ("previous", icon::CARET_LEFT),
        ("next", icon::CARET_RIGHT),
        ("actual", icon::MAGNIFYING_GLASS),
        ("edit", icon::PENCIL),
        ("print", icon::PRINTER),
        ("reading", icon::BOOK_OPEN),
        ("find", icon::BINOCULARS),
        ("upload", icon::CLOUD_ARROW_UP),
        ("bold", icon::TEXT_B),
        ("italic", icon::TEXT_ITALIC),
    ] {
        writeln!(
            css,
            ".office-tool.cmd-{id}::before{{--glyph:url(data:image/svg+xml;base64,{})}}",
            STANDARD.encode(svg)
        )
        .unwrap();
    }
    css
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glory_command_groups_have_matching_menu_entries_and_icons() {
        let icons = css();
        for mode in [
            Mode::Pdf,
            Mode::Reader("writer", false),
            Mode::Reader("writer", true),
            Mode::Reader("calc", false),
            Mode::Reader("slides", false),
            Mode::Writer(false),
            Mode::Writer(true),
        ] {
            let groups = mode.menus();
            for id in mode.tools().into_iter().flatten() {
                if matches!(*id, "scale" | "styles" | "pages") {
                    continue;
                }
                assert!(
                    groups.iter().any(|(_, _, items)| items.contains(id)),
                    "{id}"
                );
                assert!(icons.contains(&format!(".cmd-{id}::before")), "{id}");
            }
            for zh in [true, false] {
                let html = glory::ssr::render(command_bar(mode, zh)).unwrap();
                assert!(html.contains("office-menubar") && html.contains("office-toolbar"));
                assert!(!html.contains("<script"));
            }
        }
    }

    #[test]
    fn writer_and_reader_expose_only_applicable_destinations() {
        let local = document_ui(Mode::Writer(false), false).unwrap();
        let remote = document_ui(Mode::Writer(true), true).unwrap();
        let preview = document_ui(Mode::Reader("writer", false), false).unwrap();
        assert!(local.contains("cmd-save_as") && !local.contains("cmd-upload"));
        assert!(remote.contains("cmd-upload") && !remote.contains("cmd-save"));
        assert!(preview.contains("reader-paper") && !preview.contains("writer-body"));
        assert!(!preview.contains("cmd-edit") && !preview.contains("cmd-save"));
    }
}
