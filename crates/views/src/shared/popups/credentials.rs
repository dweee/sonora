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
}

/// The fields of a sign-in to a server of the user's own: its address, the username and the
/// password. The screen that offers the sign-in keeps them, so what is typed survives a redraw.
#[derive(Clone)]
pub(crate) struct Credentials {
    server: Entity<Input>,
    username: Entity<Input>,
    password: Entity<Input>,
}

impl Credentials {
    pub(crate) fn new(cx: &mut App) -> Self {
        let fields = Self {
            server: cx.new(|cx| Input::new("login-server-hint", cx).name("common-server-address")),
            username: cx.new(|cx| Input::new("", cx).name("login-username-hint")),
            password: cx.new(|cx| Input::new("", cx).name("login-password-hint").masked()),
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

    fn all(&self) -> [&Entity<Input>; 3] {
        [&self.server, &self.username, &self.password]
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

    /// The address, username and password typed for the account `asking` names, or `None`
    /// while one of them is missing. A service's own address stands in for the one a server
    /// asks for. A Jellyfin account may have no password, and leaving out both the username and
    /// the password signs in to Jellyfin by Quick Connect.
    pub(crate) fn filled(&self, asking: &Asking, cx: &App) -> Option<(String, String, String)> {
        let slug = asking.slug;
        let server = match &asking.service {
            Some((_, address)) => address.clone(),
            None => self.server.read(cx).text().to_string(),
        };
        let username = self.username.read(cx).text().to_string();
        let password = self.password.read(cx).text().to_string();
        let jellyfin = music::credentials::kind(slug) == "jellyfin";
        let quick_connect = jellyfin && username.trim().is_empty() && password.is_empty();
        let missing = server.trim().is_empty()
            || (username.trim().is_empty() && !quick_connect)
            || (password.is_empty() && !jellyfin);
        (!missing).then_some((server, username, password))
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

/// The dialog that asks for a server's address and the account on it. A Jellyfin server also
/// offers Quick Connect, which needs only the address. A service that names its own address
/// asks for the account alone.
#[derive(IntoElement)]
pub(crate) struct CredentialsPrompt {
    fields: Credentials,
    provider: &'static str,
    /// The name of the service signing in, for a provider that names its own address.
    service: Option<&'static str>,
    submit: Option<Action>,
    cancel: Option<Action>,
}

impl CredentialsPrompt {
    pub(crate) fn new(fields: &Credentials) -> Self {
        Self {
            fields: fields.clone(),
            provider: "subsonic",
            service: None,
            submit: None,
            cancel: None,
        }
    }

    /// Names the account signing in, whose title and explanation the dialog shows. Without
    /// one the dialog is Subsonic's.
    pub(crate) fn asking(mut self, asking: Option<&Asking>) -> Self {
        if let Some(asking) = asking {
            self.provider = asking.slug;
            self.service = asking.service.as_ref().map(|(name, _)| *name);
        }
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
            submit,
            cancel,
        } = self;
        let jellyfin = music::credentials::kind(provider) == "jellyfin";
        let (title, detail) = match (service, jellyfin) {
            (Some(name), _) => (
                t!("login-service-title", provider = name),
                t!("login-service-detail", provider = name),
            ),
            (None, true) => (t!("login-jellyfin-title"), t!("login-jellyfin-detail")),
            (None, false) => (t!("login-server-title"), t!("login-server-detail")),
        };
        let username = match service {
            Some(_) => t!("login-email-hint"),
            None => t!("login-username-hint"),
        };
        // the sign-in itself, which needs the password everywhere but on Jellyfin. On Jellyfin
        // empty account fields ask for Quick Connect, which keeps it in reach of Enter.
        let sign_in: Action = {
            let fields = fields.clone();
            let submit = submit.clone();
            Rc::new(move |_, window, cx| {
                let blank = |field: &Entity<Input>| field.read(cx).text().is_empty();
                let quick = jellyfin && blank(&fields.username) && blank(&fields.password);
                let needed = match (service.is_some(), jellyfin, quick) {
                    (true, _, _) => vec![&fields.username, &fields.password],
                    (false, true, true) => vec![&fields.server],
                    (false, true, false) => vec![&fields.server, &fields.username],
                    (false, false, _) => vec![&fields.server, &fields.username, &fields.password],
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
            .detail(detail)
            .close_button()
            .child(
                Form::new("server-form")
                    .when(service.is_none(), |form| {
                        form.field(
                            Field::new(&fields.server, cx).label(t!("common-server-address")),
                        )
                    })
                    .field(Field::new(&fields.username, cx).label(username))
                    .field(Field::new(&fields.password, cx).label(t!("login-password-hint")))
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
                            .label(t!("login-server-submit"))
                            .on_click(move |_, window, cx| clicked(&(), window, cx)),
                    )
                    .when(jellyfin, |this| {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(server: &str) -> SignIn {
        SignIn::Credentials {
            server: server.into(),
            username: String::new(),
            password: String::new(),
        }
    }

    #[test]
    fn only_a_method_that_names_its_address_is_a_service() {
        let service = Asking::new("qobuz", "Qobuz", &credentials("https://www.qobuz.com"));
        assert_eq!(
            service.service,
            Some(("Qobuz", "https://www.qobuz.com".to_owned()))
        );
        assert_eq!(
            Asking::new("subsonic", "Subsonic", &credentials("")).service,
            None
        );
        assert_eq!(
            Asking::new("subsonic", "Subsonic", &credentials("  ")).service,
            None
        );
    }
}
