//! Small menus keep their native keyboard and checkmark behavior. Larger
//! selectors search the labels once per edit and mount only visible rows.
use super::*;
use gpui::{Task, WeakEntity};
use gpui_component::{
    IndexPath,
    button::Button,
    list::{List, ListDelegate, ListItem, ListState},
    popover::{Popover, PopoverState},
};

type Choose = Rc<dyn Fn(usize, &Category, &mut App)>;

pub(super) fn menu(
    id: (&'static str, usize),
    trigger: Button,
    choices: Arc<Vec<Category>>,
    checked: HashSet<usize>,
    choose: impl Fn(usize, &Category, &mut App) + 'static,
) -> AnyElement {
    let choose: Choose = Rc::new(choose);
    if choices.len() <= 256 {
        return trigger
            .dropdown_menu(move |mut menu, _, _| {
                menu = menu.scrollable(true);
                for (i, category) in choices.iter().enumerate() {
                    let choose = choose.clone();
                    let choices = choices.clone();
                    let text = category.label.clone();
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| {
                            line(text.clone())
                                .debug_selector(move || control_id(&format!("{}-{i}", id.0), id.1))
                        })
                        .element_label(category.label.clone())
                        .checked(checked.contains(&i))
                        .on_click(move |_, _, cx| choose(i, &choices[i], cx)),
                    );
                }
                menu
            })
            .into_any_element();
    }
    Popover::new(id)
        .trigger(trigger)
        .anchor(gpui::Anchor::TopLeft)
        .content(move |_, window, cx| {
            let popup = cx.weak_entity();
            let state = window.use_keyed_state(
                ("board-list", cx.entity().entity_id()),
                cx,
                |window, cx| {
                    let list = ListState::new(
                        Choices {
                            choices: choices.clone(),
                            checked: checked.clone(),
                            choose: choose.clone(),
                            matches: None,
                            selected: None,
                            popup,
                        },
                        window,
                        cx,
                    )
                    .searchable(true);
                    list.focus_handle(cx).focus(window, cx);
                    list
                },
            );
            div()
                .debug_selector(|| "board-search-list".into())
                .w(px(290.))
                .h(px(260.))
                .child(
                    List::new(&state)
                        .size_full()
                        .search_placeholder(crate::i18n::t("boards.picker.find_a_value")),
                )
        })
        .into_any_element()
}

struct Choices {
    choices: Arc<Vec<Category>>,
    checked: HashSet<usize>,
    choose: Choose,
    matches: Option<Vec<usize>>,
    selected: Option<IndexPath>,
    popup: WeakEntity<PopoverState>,
}

impl Choices {
    fn index(&self, row: usize) -> Option<usize> {
        if let Some(matches) = &self.matches {
            matches.get(row).copied()
        } else {
            (row < self.choices.len()).then_some(row)
        }
    }
}

impl ListDelegate for Choices {
    type Item = ListItem;
    fn items_count(&self, _: usize, _: &App) -> usize {
        self.matches.as_ref().map_or(self.choices.len(), Vec::len)
    }
    fn perform_search(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = (!query.is_empty()).then(|| {
            self.choices
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.label.to_lowercase().contains(&query).then_some(i))
                .collect()
        });
        // List selects using the previous row count. Reconcile after its
        // handler, including when a typo produced zero matches.
        cx.defer_in(window, |list, window, cx| {
            let first = list.delegate().index(0).map(|_| IndexPath::default());
            list.set_selected_index(first, window, cx);
            cx.notify();
        });
        Task::ready(())
    }
    fn render_item(
        &mut self,
        ix: IndexPath,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let index = self.index(ix.row)?;
        let label = self.choices[index].label.clone();
        Some(
            ListItem::new(index)
                .accessibility_label(label.clone())
                .check_icon(gpui_component::IconName::Check)
                .confirmed(self.checked.contains(&index))
                .child(line(label)),
        )
    }
    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix;
    }
    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        if let Some(i) = self.selected.and_then(|ix| self.index(ix.row)) {
            self.cancel(window, cx);
            (self.choose)(i, &self.choices[i], cx);
        }
    }
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        _ = self.popup.update(cx, |p, cx| p.dismiss(window, cx));
    }
}
