//! Host contract checks around the unchanged NVIDIA module sources.
//! Keep the kernel module names, including standin and its inline tests.

#[path = "../../kernel/src/gpu/nvidia/events.rs"]
pub mod events;
#[path = "../../kernel/src/gpu/nvidia/framing.rs"]
pub mod framing;
#[path = "../../kernel/src/gpu/nvidia/identify.rs"]
pub mod identify;
#[path = "../../kernel/src/gpu/nvidia/msgq.rs"]
pub mod msgq;
#[path = "../../kernel/src/gpu/nvidia/pagetable.rs"]
pub mod pagetable;
#[path = "../../kernel/src/gpu/nvidia/regwin.rs"]
pub mod regwin;
#[path = "../../kernel/src/gpu/nvidia/rpcchain.rs"]
pub mod rpcchain;
#[path = "../../kernel/src/gpu/nvidia/standin.rs"]
pub mod standin;
#[path = "../../kernel/src/gpu/nvidia/submit.rs"]
pub mod submit;
#[path = "../../kernel/src/gpu/nvidia/wpr.rs"]
pub mod wpr;

#[cfg(test)]
mod contract_tests {
    use super::{framing, rpcchain, standin};

    fn device_source() -> String {
        // Read source as test input, never compile/link the QEMU implementation.
        std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../tools/nv-gsp-standin/nv_gsp_standin.c"
        )).expect("stand-in device source must be present for contract checks")
    }

    fn define_value<'a>(source: &'a str, name: &str) -> &'a str {
        let mut values = source.lines().filter_map(|line| {
            let line = line.strip_prefix("#define ")?.trim_start();
            let split = line.find(char::is_whitespace)?;
            if &line[..split] != name { return None; }
            let expression = line[split..].trim();
            if let Some((value, comment)) = expression.split_once("/*") {
                let (_, tail) = comment.split_once("*/")
                    .expect("unterminated define comment");
                assert!(tail.trim().is_empty(), "tokens after define comment: {name}");
                Some(value.trim())
            } else {
                Some(expression)
            }
        });
        let value = values.next().expect("device contract define exists");
        assert!(values.next().is_none(), "duplicate contract define: {name}");
        value
    }

    #[test]
    #[should_panic(expected = "tokens after define comment")]
    fn define_value_rejects_tokens_after_block_comment() {
        define_uint("#define X 0x1000 /* c */ + 4\n", "X");
    }

    fn define_uint(source: &str, name: &str) -> u64 {
        // Deliberately small and fail-closed: just the literal/product forms
        // used by this device. Red Hat's donated PCI vendor ID is fixed here;
        // the C definition must still select that vendor, not another alias.
        define_value(source, name)
            .trim_matches(|c| c == '(' || c == ')')
            .split('*')
            .map(|part| match part.trim() {
                "PCI_VENDOR_ID_REDHAT" => 0x1b36,
                "KiB" => 1024,
                "MiB" => 1024 * 1024,
                literal => {
                    if let Some(hex) = literal.strip_prefix("0x") {
                        u64::from_str_radix(hex, 16).expect("literal hexadecimal define")
                    } else {
                        literal.parse::<u64>().expect("literal decimal define")
                    }
                }
            })
            .try_fold(1u64, |product, factor| product.checked_mul(factor))
            .expect("contract define multiplication overflow")
    }

    #[test]
    fn standin_identity_and_limits_match_device_definitions() {
        let source = device_source();
        for (name, guest) in [
            ("NV_GSP_STANDIN_VENDOR_ID", u64::from(standin::STANDIN_VENDOR)),
            ("NV_GSP_STANDIN_DEVICE_ID", u64::from(standin::STANDIN_DEVICE)),
            ("BAR0_SIZE", standin::BAR0_BYTES),
            ("BAR1_SIZE", standin::BAR1_BYTES),
            ("FBIF_BASE_VALUE", u64::from(standin::FBIF_BASE_VALUE)),
            ("PUSH_MAX_BYTES", u64::from(standin::PUSH_MAX_BYTES)),
        ] {
            assert_eq!(guest, define_uint(&source, name), "device/guest mismatch: {name}");
        }
    }

    #[test]
    fn standin_event_selectors_and_success_match_device_dispatch() {
        let source = device_source();
        let dispatch = source.split("static void gsp_event_doorbell(")
            .nth(1).expect("event doorbell exists")
            .split("static ").next().unwrap()
            .split_whitespace().collect::<Vec<_>>().join(" ");
        for (selector, event) in [
            (standin::EVENT_DOORBELL_POST_EVENT, "EVENT_POST_EVENT"),
            (standin::EVENT_DOORBELL_RC_TRIGGERED, "EVENT_RC_TRIGGERED"),
            (standin::EVENT_DOORBELL_OS_ERROR_LOG, "EVENT_OS_ERROR_LOG"),
        ] {
            let arm = format!("case {selector}: event = {event}; break;");
            assert!(dispatch.contains(&arm), "device dispatch changed: {arm}");
        }
        let handshake = source.split("static void gsp_handle_gmcapi(")
            .nth(1).expect("GMCAPI handler exists")
            .split("static ").next().unwrap()
            .split_whitespace().collect::<Vec<_>>().join(" ");
        let initial = format!("uint32_t command, union_field = {};", standin::GMCAPI_UNION_OK);
        assert!(handshake.contains(&initial), "device handshake success changed");
        assert!(handshake.contains("wr32(out + GMCAPI_OFF_UNION, union_field);"));
        assert_eq!(standin::GMCAPI_UNION_OK, rpcchain::NV_OK);
    }

    #[test]
    fn standin_queue_geometry_matches_wire_protocol() {
        assert_eq!(u64::from(standin::ELEMENT_BYTES), framing::QUEUE_ELEMENT_SIZE_MIN);
        assert_eq!(standin::HEADER_ALIGN, framing::QUEUE_HEADER_ALIGN);
        assert_eq!(standin::ENTRY_ALIGN, framing::QUEUE_ELEMENT_ALIGN);
        assert_eq!(u64::from(standin::ELEMENT_BYTES), 1u64 << standin::ENTRY_ALIGN);
    }
}
