//! Sign-in hints, the caller, passwords and the user list.

use super::{api_error, audit, decode_body, fail, write_json, Ctx, Server, COOKIE};
use crate::auth;
use crate::http::{Request, Response};
use crate::jsonx;
use serde_json::{json, Value};

fn check_new(pw: &str) -> Result<(), &'static str> {
    if pw.chars().count() < auth::MIN_LENGTH {
        return Err("too_short");
    }
    if pw == auth::DEFAULT_PASSWORD {
        return Err("default");
    }
    Ok(())
}

impl Server {
    pub(super) fn login_hint(&self, _r: &Request, _c: &Ctx) -> Response {
        let def = self.demo || self.accounts.has_default();
        let mut out = json!({"demo": self.demo, "default": def});
        if self.demo {
            out["user"] = "admin".into();
            out["password"] = auth::DEFAULT_PASSWORD.into();
        }
        write_json(200, &out)
    }

    pub(super) fn me(&self, r: &Request, c: &Ctx) -> Response {
        let mut must = false;
        if let Some(v) = r.cookie(COOKIE) {
            must = self.mu.lock().unwrap().sessions.get(&v).map(|s| s.must_change).unwrap_or(false);
        }
        write_json(
            200,
            &json!({"user": c.user, "admin": !c.local && self.is_admin(c), "local": c.local, "token": c.tier, "must_change": must, "fixed": self.accounts.fixed(), "ldap": false}),
        )
    }

    fn writable(&self) -> Result<(), Response> {
        if self.accounts.fixed() || self.data_dir.is_empty() {
            return Err(api_error(409, "fixed"));
        }
        Ok(())
    }

    fn admin_of(&self, c: &Ctx) -> Result<(), Response> {
        self.writable()?;
        if c.user.is_empty() || c.user != self.accounts.admin() {
            return Err(api_error(403, "not_admin"));
        }
        Ok(())
    }

    pub(super) fn change_password(&self, r: &Request, c: &Ctx) -> Response {
        if let Err(e) = self.writable() {
            return e;
        }
        let (old, new) = match decode_body(r, 4096).and_then(|v| {
            jsonx::want_object(&v)?;
            Ok((jsonx::str_field(&v, "old")?, jsonx::str_field(&v, "new")?))
        }) {
            Ok(x) => x,
            Err(_) => return api_error(400, "bad_json"),
        };
        let u = c.user.clone();
        if u.is_empty() || !self.check_password(&u, &old) {
            audit(r, c, "password change refused: wrong current password", &[("user", u.clone())]);
            return api_error(403, "wrong_old");
        }
        if let Err(code) = check_new(&new) {
            return api_error(400, code);
        }
        if let Err(e) = auth::set(&self.data_dir, &u, &new) {
            return fail(&e);
        }
        audit(r, c, "password changed", &[("user", u.clone())]);
        let keep = r.cookie(COOKIE).unwrap_or_default();
        let mut st = self.mu.lock().unwrap();
        st.sessions.retain(|k, se| se.user != u || *k == keep);
        if let Some(se) = st.sessions.get_mut(&keep) {
            if se.user == u {
                se.must_change = false;
            }
        }
        drop(st);
        write_json(200, &json!({}))
    }

    pub(super) fn list_users(&self, _r: &Request, c: &Ctx) -> Response {
        if let Err(e) = self.admin_of(c) {
            return e;
        }
        write_json(200, &json!({"users": self.accounts.users(), "admin": self.accounts.admin()}))
    }

    pub(super) fn put_user(&self, r: &Request, c: &Ctx) -> Response {
        if let Err(e) = self.admin_of(c) {
            return e;
        }
        let (user, password, reset) = match decode_body(r, 4096).and_then(|v| {
            jsonx::want_object(&v)?;
            Ok((jsonx::str_field(&v, "user")?, jsonx::str_field(&v, "password")?, jsonx::bool_field(&v, "reset")?))
        }) {
            Ok(x) => x,
            Err(_) => return api_error(400, "bad_json"),
        };
        let user = user.trim().to_string();
        if user.is_empty() || user.contains([':', ' ', '\t', '\r', '\n']) || user.starts_with('#') || user.len() > 64 {
            return api_error(400, "bad_user");
        }
        if let Err(code) = check_new(&password) {
            return api_error(400, code);
        }
        let exists = self.accounts.users().iter().any(|u| *u == user);
        if exists && !reset {
            return api_error(409, "exists");
        }
        if !exists && reset {
            return api_error(404, "no_user");
        }
        if let Err(e) = auth::set(&self.data_dir, &user, &password) {
            return fail(&e);
        }
        if reset {
            audit(r, c, "password reset", &[("user", user.clone())]);
            self.mu.lock().unwrap().sessions.retain(|_, se| se.user != user);
        } else {
            audit(r, c, "user created", &[("user", user.clone())]);
        }
        write_json(200, &json!({}))
    }

    pub(super) fn delete_user(&self, r: &Request, c: &Ctx) -> Response {
        if let Err(e) = self.admin_of(c) {
            return e;
        }
        let mut u = r.query().get("user");
        if u.is_empty() {
            if let Ok(v) = decode_body(r, 4096) {
                if let Some(Value::String(s)) = jsonx::field(&v, "user") {
                    u = s.clone();
                }
            }
        }
        if u == c.user {
            return api_error(400, "self");
        }
        if let Err(e) = auth::delete(&self.data_dir, &u) {
            if e == auth::ERR_LAST_USER {
                return api_error(400, "last_user");
            }
            if e.starts_with("no user") {
                return api_error(404, "no_user");
            }
            return fail(&e);
        }
        audit(r, c, "user deleted", &[("user", u.clone())]);
        write_json(200, &json!({}))
    }
}
