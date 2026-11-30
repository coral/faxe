//! Conversions between Rust values and PJSIP strings, statuses and SDP.
use super::*;

pub(crate) fn pjstr(value: &str) -> pj::pj_str_t {
    pj::pj_str_t {
        ptr: value.as_ptr().cast_mut().cast(),
        slen: value.len() as _,
    }
}
pub(crate) fn check(status: pj::pj_status_t) -> Result<()> {
    if status == 0 {
        return Ok(());
    }
    let mut buffer = [0 as std::ffi::c_char; 256];
    if (pj::PJMEDIA_ERRNO_START..=pj::PJMEDIA_ERRNO_END).contains(&(status as u32)) {
        let message =
            unsafe { pj::pjmedia_strerror(status, buffer.as_mut_ptr(), buffer.len() as _) };
        return Err(Error::Sip(format!("{} ({status})", unsafe {
            string(message)
        })));
    }
    let message = unsafe { pj::pj_strerror(status, buffer.as_mut_ptr(), buffer.len() as _) };
    Err(Error::Sip(unsafe { string(message) }))
}
pub(super) unsafe fn string(value: pj::pj_str_t) -> String {
    if value.ptr.is_null() || value.slen <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(unsafe {
        std::slice::from_raw_parts(value.ptr.cast(), value.slen as usize)
    })
    .into_owned()
}
pub(super) unsafe fn parse_sdp(
    pool: *mut pj::pj_pool_t,
    source: &str,
) -> Result<*mut pj::pjmedia_sdp_session> {
    unsafe {
        let mut owned = pj::pj_str_t::default();
        pj::pj_strdup_with_null(pool, &mut owned, &pjstr(source));
        let mut sdp = ptr::null_mut();
        check(pj::pjmedia_sdp_parse(
            pool,
            owned.ptr,
            owned.slen as _,
            &mut sdp,
        ))?;
        Ok(sdp)
    }
}
pub(super) unsafe fn print_sdp(sdp: *const pj::pjmedia_sdp_session) -> Result<String> {
    if sdp.is_null() {
        return Err(Error::Sip("Missing session description".into()));
    }
    let mut buffer = vec![0_u8; 65536];
    let size = unsafe { pj::pjmedia_sdp_print(sdp, buffer.as_mut_ptr().cast(), buffer.len()) };
    if size < 0 {
        return Err(Error::Sip("Session description exceeds 64 KiB".into()));
    }
    Ok(String::from_utf8_lossy(&buffer[..size as usize]).into_owned())
}
pub(super) fn credential<'a>(account: &'a Account<'a>) -> Option<pj::pjsip_cred_info> {
    account.password.map(|password| pj::pjsip_cred_info {
        realm: pjstr("*"),
        scheme: pjstr("digest"),
        username: pjstr(account.auth_username.unwrap_or(account.username)),
        data_type: 0,
        data: pjstr(password),
        ..Default::default()
    })
}
pub(super) unsafe fn route_set(
    pool: *mut pj::pj_pool_t,
    proxy: &str,
) -> Result<*mut pj::pjsip_route_hdr> {
    unsafe {
        let mut proxy = proxy.to_owned();
        if !proxy.contains(";lr") {
            proxy.push_str(";lr");
        }
        let mut owned = pj::pj_str_t::default();
        pj::pj_strdup_with_null(pool, &mut owned, &pjstr(&proxy));
        let uri = pj::pjsip_parse_uri(pool, owned.ptr, owned.slen as _, 0);
        if uri.is_null() {
            return Err(Error::Invalid("Invalid outbound proxy URI".into()));
        }
        let head = pj::pjsip_route_hdr_create(pool);
        let route = pj::pjsip_route_hdr_create(pool);
        (*head).next = route;
        (*head).prev = route;
        (*route).next = head;
        (*route).prev = head;
        (*route).name_addr.uri = uri;
        Ok(head)
    }
}
