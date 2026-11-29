# UI Primitives and Interaction Conventions

## Design Goals

The main window handles navigation, file browsing, and transfer status. Tasks that require input and submission, such as creating, editing, importing, and authenticating, use separate modal dialogs; forms are not inserted above the file area. New permanent buttons are not the default entry point for each new feature.

Input focus only changes the color of the existing 1px border, without stacking an outer outline, shadow, or thick border; mouse and keyboard focus behave identically. Button keyboard focus uses a thin inner line, keeping a recognizable focus state.

Font sizes use CSS variables centrally: body 14px, labels and code 13px, auxiliary information at least 12px, group headings 16px, page titles 20px. Supplementary explanations go into an adjacent `?`, which supports hover, keyboard focus, and click-to-pin, and closes on mouse leave / outside click or Escape; hints are constrained within the window. Operation targets, actual status, validation errors, and replace/disconnect warnings that affect the current decision are still shown in place.

Script favorites live inside Scripts and reuse the stars of the official/personal lists, without adding global navigation. Hollow/solid SVGs distinguish state by both shape and color, the button name switches with state between "Add to favorites / Remove from favorites", and it is keyboard operable. The favorites page still shows install instructions, versions, or personal edit entries according to the actual source of each row, and empty lists and searches with no results are indicated separately.

Files, system software, resource overview, and system logs each use a separate workspace. The bottom "Operation log" records client operations and is clearly distinguished from the remote "System log"; view entries in hints should switch to the page that actually hosts the log.

The default language is English, with live switching to Simplified Chinese from Settings. General product copy is centralized in `assets/translations.tsv`, and Windows-specific WSL copy uses `assets/translations-wsl.tsv`. User-named sites, groups, paths, and remote output are not translated. Themes are Dark / Light, using unified color variables and semantic selected states.

Switching language updates existing text, preserving the app and navigation button instances; the language is not refreshed by destroying the whole UI tree. A navigation action immediately following the switch should take effect immediately, with no automatic extra click or forced jump.

## English Capitalization in the Internal Desktop

The Arcnix internal desktop uses sentence case. Menu bars, context menus, submenus, settings sections, dialog titles, buttons, tooltips, and accessible names all follow the same rule. The first letter of the first word of a phrase is capitalized and other ordinary words are lowercase. For example `New window`, `Make alias`, `Customize folder…`, `Date & time`, and `Toggle sidebar`. Single-word commands are written `Close`. The same action uses the same capitalization when opened from different entry points. [Microsoft capitalization guide](https://learn.microsoft.com/en-us/style-guide/capitalization) · [Microsoft menu label guide](https://learn.microsoft.com/en-us/windows/win32/uxguide/cmd-menus#labels)

App names, explicitly referenced page or location names, technical names, and abbreviations keep their official spelling. For example `Open in Code Editor` refers to an app, `Move to Trash` refers to a location named `Trash`, and `Markdown` in `Open Markdown preview to the side` is a format name. Ordinary UI parts are lowercase within phrases, such as `Floating dock`. Key names, units, and technical identifiers keep their own forms, such as `Ctrl+C`, `SSH`, `macOS`, `MiB`.

Edit the English copy provided by Arcnix directly, while checking the translation table, accessible names, and the UI tests that use those names. File names, bookmarks, remote output, commands bundled with third-party editors and extensions, and web content keep their source spelling. Native menus of the host system follow the corresponding platform guidelines. GNOME and Apple both specify title case for native menus, such as `Always on Top`. [GNOME menu guide](https://developer.gnome.org/hig/patterns/controls/menus.html) · [Apple menu guide](https://developer.apple.com/design/human-interface-guidelines/menus)

## Information Hierarchy

| Area | Content | Content it does not carry |
| --- | --- | --- |
| Top bar | Brand on the left, module tabs on the right, and on the far right the current server, SSH status, and unified connection action | Permanent password input, server edit form, an extra second-level connection toolbar |
| Sidebar | Search, group and server navigation, create and import entries, Settings at the bottom | Permanent edit/delete buttons, group name and import path forms |
| File area | Symmetric local/remote panels, paths, directory lists, and selection-related actions | Forms unrelated to server configuration |
| Bottom activity area | Two views: transfers and operation log | Multi-level toolbars and log cards expanded at the same time |
| Modal layer | Title, fields, in-place feedback, cancel, and primary submit action for a single task | Workbench tools unrelated to the current task |

## Visual Primitives

- Pages are organized on a unified spacing scale: 4px base unit, control spacing typically 8px, area padding 16–24px. Control height, border, corner radius, font size, and focus ring are controlled by unified CSS classes.
- Buttons distinguish primary actions, normal actions, borderless lightweight actions, icon actions, and dangerous actions. One task highlights only one primary action. Do not repeat different fill colors and borders for every action.
- Closing consistently uses Sapid `CloseButton`; generic tool actions such as navigation, refresh, more, filter, expand/collapse, and queue cancel/retry use `ActionIcon`. Icon buttons contain no visible text and must have accurate Chinese accessible names and hover/keyboard hints.
- Primary actions that need explicit intent, such as save, connect, upload/download, and create, keep text; when an icon is needed before the text, use the same SVG set, and do not concatenate characters such as arrows or plus signs. All icons use a 24×24 canvas, uniform stroke width, and 16px display size, with buttons using a 30px hit area.
- Form labels are always visible, with fields stacked vertically or arranged in two columns by semantics; the port uses a compact width and the host takes the remaining width.
- The private key path keeps manual input, and provides Browse… on the same row; it opens the system file picker, fills back on success, and keeps the original value on cancel.
- Settings uses a separate workspace, divided into General, Appearance, Files, and Monitoring, without adding top business tabs. Changes are applied only after saving succeeds, and errors are shown in place.
- Lists are organized as rows with light separators, without embedding another standalone card in each row. Selected, hover, focus, and disabled states each have a clear and consistent appearance.
- The path, filter, column headers, and bottom selection status of the dual-pane panels use a consistent order. Font size and column width are consistent. Directory names can open the directory, and ordinary files do not show an unusable "Open" button.
- A 10px hit area and a centered thin divider line are used between the left and right file panes, and can be dragged; the ratio is saved per server, restored on switch and restart, and a narrow window only adjusts the current display without overwriting the saved preference.
- All scroll areas uniformly use a 6px scrollbar with arrows hidden and a transparent track; the thumb is low-contrast and darkens on hover.
- File conflicts use a unified modal, showing metadata on both sides, overwrite/skip, and an explicit scope of application. The default is skip, and closing or canceling ends the queue; future connection rules are saved per server and direction, with a reset entry.
- The name, size, and modification time column headers directly handle sorting, and no longer sit alongside a cycling "sort field" and "ascending/descending" button.
- Filtering is a tool expanded on demand, so that each panel does not always carry a whole row of auxiliary buttons.

## Font Size and On-Demand Help

Body and ordinary buttons are 14px, field labels 13px, auxiliary information minimum 12px, code 13px, and area/page titles 16–20px. Use the `--font-*` variables to adjust uniformly, while checking control heights, table column widths, and narrow-window wrapping; overall scaling is not used in place of typography.

Use `help_ui` to provide a circular `?` beside titles or controls. Explanations are not shown by default; hover or keyboard focus shows them, click pins them, and clicking again, clicking outside, or Esc closes them. When a hint is open, Esc closes the hint first, keeping the current form; scrolling, window changes, or unmounting of the original control close it. The hint stays within the viewport, the mouse can move into it to read, and accessible name and description association are supported. Custom parameter descriptions are shown as the user's original text.

Explanations of usage, tool dependencies, saving scope, and so on are collected in the relevant hints. Execution plans, target scope, actual status, errors, and brief risk notices for irreversible operations are shown directly, without requiring the user to open help before making a decision.

## Servers and Groups

The overview entry inside Servers aggregates local records with sampling times, without adding an icon navigation layer. Issues, pending verification, and backup coverage are shown separately, and the original connection controls and single-machine tools remain in the server workspace; returning to the current workspace keeps the connection and terminal. Search / tag filtering and pagination keep the selected targets, and the hidden count includes other pages; missing records are not shown as zero or healthy. Per-policy details and usage instructions are put into `?`.

- Creating/editing a server uses the same modal primitive, with the title distinguishing "New server" and "Edit server". Cancel does not save and does not affect existing connections.
- The authentication method uses a directly selectable "Password / Private key" segmented control; only the private key method shows the private key field. Groups use an explicit option list, avoiding the implicit selection of "click to switch to the next item".
- Each server entry consists of "Select server" and a separate "More actions" button; buttons are not nested.
- `…` is not shown by default, and is shown when the mouse hovers over the entry, keyboard focus enters the entry, or the menu is open. The hidden state keeps focusability, so keyboard users can discover the menu via Tab.
- Edit and delete belong to the server the menu points to, and do not depend on another global selected state. Delete first opens a confirmation dialog containing the specific server name.
- Group create/rename and SSH config import also use the same dialog structure, avoiding permanently occupying the sidebar.

## Files, Queue, and Feedback

- File/directory selection and opening a directory are two distinct actions, and the selected state does not rely on color alone.
- Upload and download are placed in the action area of their respective source panels. When not connected, nothing is selected, or the directory has not been read successfully, actions must have an appropriate disabled state or clear feedback.
- Create directory and rename enter a dialog through the file panel's more menu, and do not share a dangling "new/rename name" input box.
- Queue pause only stops subsequent scheduling and does not imply that the current transfer is paused. Cancel, failure, and completion keep their original semantics.
- Form validation errors are shown in place, keeping the input. System and network errors are written to the log; the current task must not rely solely on the user switching the log view to know of a failure.
- The operation log and transfers use the same activity area; server resources uniformly use the top "Resource overview", avoiding stacking several low-priority panels vertically beneath the main file area.

## Interaction Boundaries of the Desktop Host

The current Glory Wry `0.7.0` supports ordinary View, Button, Input, Check, keyboard commands, input submission, focus operations, and inert semantics, but does not support advanced Layer, Select, focus_scope, and menu metadata. Therefore dialogs / popup action lists are implemented with plain controls built in Rust, named groups, and CSS positioning, without calling component capabilities the host explicitly rejects.

Wry currently does not support default Graphic icon drawing. `icons.rs` fills decorative SVG masks through Sapid's icon slots, preserving the button, disabled, and focus behavior of `CloseButton`/`ActionIcon`, with the color inheriting currentColor. Icon assets are in `assets/icons`, embedded at build time, and no external resources are loaded; text labels are not used directly to pass for icons.

- `Escape` is handled through an ancestor `keyboard` listener and `KeyboardCommand::Dismiss`, closing the current menu/dialog first.
- Enter in the path bar is handled through the input's `commit` event. Avoid adding both a global Submit and a field commit, which would cause duplicate submission.
- When a dialog appears, set `Semantics.inert = true` on the background area; the backdrop does not enter the normal Tab order; initial focus moves into the dialog, and after closing it is restored to a valid trigger control.
- Dialogs use `Role::Dialog` and an accessible name. The current host does not yet support a full native modal Layer/focus scope; a visual backdrop must not be equated with full native modal accessibility support.
- Hidden views/menus can no longer accept clicks or keyboard input. Popup menus must not be clipped and hidden by sidebar scrolling; narrow windows and long lists need to be actually checked.

## Acceptance Scenarios

1. An empty-configuration window shows only a clear create entry and the file workspace, with no edit/delete buttons for nonexistent objects and no configuration input forms.
2. Creating a server is a separate modal layer; the password method does not show the private key field; errors are shown within the dialog; after cancel the file area layout does not change.
3. With at least two servers, after hovering over A's `…`, edit/delete always act on A, even if B is currently selected.
4. The menu can be opened via the button and closed by Escape and outside click; keyboard focus can discover the more button that is shown only on hover.
5. After a dialog opens, background controls cannot be operated; after closing, navigation can continue from the original position.
6. When the window shrinks, the file area keeps a usable height, the dialog scrolls internally, the submit button is accessible, and the bottom activity area does not take over the whole workbench.
7. Selecting files, entering directories, upload/download, sorting and filtering, rename, create directory, queue pause/retry, and log viewing all keep their original actual functionality.
