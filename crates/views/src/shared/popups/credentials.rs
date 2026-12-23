use std::rc::Rc;

use gpui::{
    App, AppContext as _, Entity, Focusable as _, IntoElement, RenderOnce, Window, div, prelude::*,
};
use i18n::t;
use music::SignIn;
use ui::{Button, Field, Form, Input, Modal};

type Action = Rc<dyn Fn(&(), &mut Window, &mut App)>;

/// Who a credentials form signs in to: the account's slug, and for a provider that is one
/// service rather than a server of the user's own, its name and the address it always signs in
/// at, so the form asks for the account alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asking {
    pub(crate) slug: &'static str,
    service: Option<(&'static str, String)>,
}

impl Asking {
    /// The form for the account `slug` of the provider `name`, from the credentials method the
    /// provider offers. A method that names its address already is a service's.
    pub(crate) fn new(slug: &'static str, name: &'static str, method: &SignIn) -> Self {
        let service = match method {
            SignIn::Credentials { server, .. } if !server.trim().is_empty() => {
                Some((name, server.clone()))
            }
            _ => None,
        };
        Self { slug, service }
    }

    /// The form for a server of the user's own, such as when editing its stored sign-in.
    pub(crate) fn server(slug: &'static str) -> Self {
        Self {
            slug,
            service: None,
        }
    }
}

/// The fields of a sign-in to a server of the user's own: its address, the username, the
/// password and the name the user gives the connection. The screen that offers the sign-in
/// keeps them, so what is typed survives a redraw.
#[derive(Clone)]
pub(crate) struct Credentials {
    server: Entity<Input>,
    username: Entity<Input>,
    password: Entity<Input>,
    name: Entity<Input>,
}

impl Credentials {
    pub(crate) fn new(cx: &mut App) -> Self {
        let fields = Self {
            server: cx.new(|cx| Input::new("login-server-hint", cx).name("common-server-address")),
            username: cx.new(|cx| Input::new("", cx).name("login-username-hint")),
            password: cx.new(|cx| Input::new("", cx).name("login-password-hint").masked()),
            name: cx.new(|cx| {
                Input::new("login-connection-name-hint", cx).name("login-connection-name")
            }),
        };
        // a field marked as missing loses the mark as soon as something is typed into it
        for field in fields.all() {
            cx.observe(field, |field, cx| {
                if !field.read(cx).text().trim().is_empty() {
                    field.update(cx, |input, cx| input.set_invalid(false, cx));
                }
            })
            .detach();
        }
        fields
    }

    fn all(&self) -> [&Entity<Input>; 4] {
        [&self.server, &self.username, &self.password, &self.name]
    }

    /// Fills the fields from a stored sign-in for editing it, leaving the password empty so
    /// the stored one stays unless the user types another.
    pub(crate) fn fill(&self, connection: &music::Connection, cx: &mut App) {
        self.clear(cx);
        let name = connection.name.clone().unwrap_or_default();
        for (field, text) in [
            (&self.server, connection.server.as_str()),
            (&self.username, connection.username.as_str()),
            (&self.name, name.as_str()),
        ] {
            field.update(cx, |input, cx| input.set_text(text, cx));
        }
    }

    /// Names the account field for what `asking` signs in to, so a screen reader asks for an
    /// email where the form does.
    pub(crate) fn ask(&self, asking: &Asking, cx: &mut App) {
        let name = match asking.service {
            Some(_) => "login-email-hint",
            None => "login-username-hint",
        };
        self.username
            .update(cx, |input, cx| input.set_name(Some(name.into()), cx));
    }

    /// Empties every field and clears the missing marks.
    pub(crate) fn clear(&self, cx: &mut App) {
        for field in self.all() {
            field.update(cx, |input, cx| {
                input.set_text("", cx);
                input.set_invalid(false, cx);
            });
        }
    }

    /// The sign-in typed for the account `asking` names, or `None` while a field it needs is
    /// missing. A service's own address stands in for the one a server asks for.
    /// A Jellyfin account may have no password, and leaving out both the username and the
    /// password of a new Jellyfin sign-in asks for Quick Connect. An edit of a stored sign-in
    /// (`editing`) may leave the password empty to keep the stored one.
    pub(crate) fn filled(&self, asking: &Asking, editing: bool, cx: &App) -> Option<SignIn> {
        let slug = asking.slug;
        let server = match &asking.service {
            Some((_, address)) => address.clone(),
            None => self.server.read(cx).text().to_string(),
        };
        let username = self.username.read(cx).text().to_string();
        let password = self.password.read(cx).text().to_string();
        let name = self.name.read(cx).text().trim().to_string();
        let jellyfin = music::credentials::kind(slug) == "jellyfin";
        let quick_connect =
            jellyfin && !editing && username.trim().is_empty() && password.is_empty();
        let missing = server.trim().is_empty()
            || (username.trim().is_empty() && !quick_connect)
            || (password.is_empty() && !jellyfin && !editing);
        (!missing).then(|| SignIn::Credentials {
            server,
            username,
            password,
            name: (!name.is_empty()).then_some(name),
        })
    }

    /// Marks every field in `needed` that is still empty and moves the focus to the first of
    /// them. Returns whether all of them hold something.
    fn check(&self, needed: &[&Entity<Input>], window: &mut Window, cx: &mut App) -> bool {
        let empty: Vec<&Entity<Input>> = needed
            .iter()
            .copied()
            .filter(|field| field.read(cx).text().trim().is_empty())
            .collect();
        for field in &empty {
            field.update(cx, |input, cx| input.set_invalid(true, cx));
        }
        if let Some(first) = empty.first() {
            let focus = first.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        empty.is_empty()
    }
}

/// The dialog that asks for a server's address, the account on it and a name for the
/// connection. A new Jellyfin sign-in also offers Quick Connect, which needs only the address.
/// The same dialog edits a stored sign-in. A service that names its own address asks for the
/// account alone.
#[derive(IntoElement)]
pub(crate) struct CredentialsPrompt {
    fields: Credentials,
    provider: &'static str,
    /// The name of the service signing in, for a provider that names its own address.
    service: Option<&'static str>,
    editing: bool,
    submit: Option<Action>,
    cancel: Option<Action>,
}

impl CredentialsPrompt {
    pub(crate) fn new(fields: &Credentials) -> Self {
        Self {
            fields: fields.clone(),
            provider: "subsonic",
            service: None,
            editing: false,
            submit: None,
            cancel: None,
        }
    }

    /// Names who signs in, from the form's `Asking`: its provider, and the service when it names
    /// its own address. With none the default Subsonic form shows.
    pub(crate) fn asking(mut self, asking: Option<&Asking>) -> Self {
        if let Some(asking) = asking {
            self.provider = asking.slug;
            self.service = asking.service.as_ref().map(|(name, _)| *name);
        }
        self
    }

    /// Names the provider signing in, whose title and explanation the dialog shows.
    /// Subsonic's is the default.
    pub(crate) fn provider(mut self, slug: &'static str) -> Self {
        self.provider = slug;
        self
    }

    /// Edits a stored sign-in instead of making a new one, so the password may stay empty to
    /// keep the stored one and the button saves rather than signs in.
    pub(crate) fn editing(mut self, editing: bool) -> Self {
        self.editing = editing;
        self
    }

    pub(crate) fn on_submit(
        mut self,
        handler: impl Fn(&(), &mut Window, &mut App) + 'static,
    ) -> Self {
        self.submit = Some(Rc::new(handler));
        self
    }

    pub(crate) fn on_cancel(
        mut self,
        handler: impl Fn(&(), &mut Window, &mut App) + 'static,
    ) -> Self {
        self.cancel = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for CredentialsPrompt {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            fields,
            provider,
            service,
            editing,
            submit,
            cancel,
        } = self;
        let jellyfin = music::credentials::kind(provider) == "jellyfin";
        let (title, detail) = match (editing, service, jellyfin) {
            (true, _, _) => (t!("login-server-edit-title"), None),
            (false, Some(name), _) => (
                t!("login-service-title", provider = name),
                Some(t!("login-service-detail", provider = name)),
            ),
            (false, None, true) => (
                t!("login-jellyfin-title"),
                Some(t!("login-jellyfin-detail")),
            ),
            (false, None, false) => (t!("login-server-title"), Some(t!("login-server-detail"))),
        };
        let username_label = match service {
            Some(_) => t!("login-email-hint"),
            None => t!("login-username-hint"),
        };
        let submit_label = match editing {
            true => t!("common-save"),
            false => t!("login-server-submit"),
        };
        // the sign-in itself, which needs the password everywhere but on Jellyfin. On a new
        // Jellyfin sign-in empty account fields ask for Quick Connect, which keeps it in reach of
        // Enter.
        let sign_in: Action = {
            let fields = fields.clone();
            let submit = submit.clone();
            Rc::new(move |_, window, cx| {
                let blank = |field: &Entity<Input>| field.read(cx).text().is_empty();
                let quick =
                    jellyfin && !editing && blank(&fields.username) && blank(&fields.password);
                let needed = match (service.is_some(), jellyfin, quick, editing) {
                    (true, _, _, _) => vec![&fields.username, &fields.password],
                    (false, true, true, _) => vec![&fields.server],
                    (false, true, false, _) | (false, false, _, true) => {
                        vec![&fields.server, &fields.username]
                    }
                    (false, false, _, false) => {
                        vec![&fields.server, &fields.username, &fields.password]
                    }
                };
                if !fields.check(&needed, window, cx) {
                    return;
                }
                if let Some(submit) = &submit {
                    submit(&(), window, cx);
                }
            })
        };
        // Quick Connect needs only the address, and empty account fields are what ask for it
        let quick_connect = {
            let fields = fields.clone();
            let submit = submit.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                if !fields.check(&[&fields.server], window, cx) {
                    return;
                }
                for field in [&fields.username, &fields.password] {
                    field.update(cx, |input, cx| {
                        input.set_text("", cx);
                        input.set_invalid(false, cx);
                    });
                }
                if let Some(submit) = &submit {
                    submit(&(), window, cx);
                }
            }
        };
        let dismiss = move |_: &(), window: &mut Window, cx: &mut App| {
            if let Some(cancel) = &cancel {
                cancel(&(), window, cx);
            }
        };
        let (submitted, clicked) = (sign_in.clone(), sign_in);

        Modal::new("server-prompt", title)
            .when_some(detail, |modal, detail| modal.detail(detail))
            .close_button()
            .child(
                Form::new("server-form")
                    .when(service.is_none(), |form| {
                        form.field(
                            Field::new(&fields.server, cx)
                                .label(t!("common-server-address"))
                                .required(true),
                        )
                    })
                    .field(
                        Field::new(&fields.username, cx)
                            .label(username_label)
                            .required(!jellyfin || editing),
                    )
                    .field(
                        Field::new(&fields.password, cx)
                            .label(t!("login-password-hint"))
                            .required(!jellyfin && !editing)
                            .when(editing, |field| field.note(t!("login-password-keep"))),
                    )
                    .when(service.is_none(), |form| {
                        form.field(Field::new(&fields.name, cx).label(t!("login-connection-name")))
                    })
                    .on_submit(move |_, window, cx| submitted(&(), window, cx))
                    .on_dismiss(dismiss.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .pt_2()
                    .child(
                        Button::new("submit-server")
                            .primary()
                            .large()
                            .w_full()
                            .label(submit_label)
                            .on_click(move |_, window, cx| clicked(&(), window, cx)),
                    )
                    .when(jellyfin && !editing, |this| {
                        this.child(
                            Button::new("quick-connect")
                                .outline()
                                .large()
                                .w_full()
                                .label(t!("login-quick-connect"))
                                .on_click(quick_connect),
                        )
                    }),
            )
            .on_dismiss(dismiss)
    }
}
