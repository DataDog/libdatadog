// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#include <node_api.h>
#include <datadog/library-config.h>

static const napi_type_tag resolver_tag = {
    UINT64_C(0x5f293a0a490d44bc), UINT64_C(0xb229c4f1061c2c80),
};

static napi_value fail(napi_env env, const char *message) {
    napi_throw_error(env, NULL, message);
    return NULL;
}

static void drop_resolver(napi_env env, void *data, void *hint) {
    (void)env;
    (void)hint;
    ddog_config_core_drop(data);
}

static napi_value new_resolver(napi_env env, napi_callback_info info) {
    napi_value target;
    napi_value self;
    if (napi_get_new_target(env, info, &target) != napi_ok || target == NULL ||
        napi_get_cb_info(env, info, NULL, NULL, &self, NULL) != napi_ok ||
        napi_type_tag_object(env, self, &resolver_tag) != napi_ok) {
        return fail(env, "JsConfigResolver requires new");
    }

    struct ddog_CoreConfigResolver *resolver = ddog_config_core_new_portable();
    if (napi_wrap(env, self, resolver, drop_resolver, NULL, NULL) != napi_ok) {
        ddog_config_core_drop(resolver);
        return fail(env, "Could not attach the configuration resolver");
    }

    return self;
}

static napi_value request(napi_env env, napi_callback_info info) {
    size_t count = 1;
    napi_value input;
    napi_value self;
    napi_value backing;
    bool tagged;
    bool is_buffer;
    bool is_array_buffer;
    void *resolver;
    void *bytes;
    size_t length;
    if (napi_get_cb_info(env, info, &count, &input, &self, NULL) != napi_ok ||
        count != 1 ||
        napi_check_object_type_tag(env, self, &resolver_tag, &tagged) != napi_ok ||
        !tagged ||
        napi_unwrap(env, self, &resolver) != napi_ok ||
        napi_is_buffer(env, input, &is_buffer) != napi_ok ||
        !is_buffer ||
        napi_get_typedarray_info(env, input, NULL, NULL, NULL, &backing, NULL) != napi_ok ||
        napi_is_arraybuffer(env, backing, &is_array_buffer) != napi_ok ||
        !is_array_buffer ||
        napi_get_buffer_info(env, input, &bytes, &length) != napi_ok ||
        length > PTRDIFF_MAX) {
        return fail(env, "Expected a config resolver and an unshared request Buffer");
    }

    // An ArrayBuffer cannot be written by another worker while Rust borrows it.
    struct ddog_StringWrapperResult reply =
        ddog_config_core_request(resolver, (ddog_ByteSlice){.ptr = bytes, .len = length});
    if (reply.tag == DDOG_STRING_WRAPPER_RESULT_OK) {
        ddog_CharSlice payload = ddog_StringWrapper_message(&reply.ok);
        napi_value output;
        napi_status status = napi_create_buffer_copy(
            env, payload.len, payload.ptr, NULL, &output);
        ddog_StringWrapper_drop(&reply.ok);
        if (status != napi_ok) {
            return fail(env, "Could not copy the configuration reply");
        }
        return output;
    }

    ddog_CharSlice reason = ddog_Error_message(&reply.err);
    napi_value message;
    napi_status status = napi_create_string_utf8(env, reason.ptr, reason.len, &message);
    ddog_Error_drop(&reply.err);
    napi_value error;
    if (status != napi_ok || napi_create_error(env, NULL, message, &error) != napi_ok) {
        return fail(env, "Could not create the configuration error");
    }
    napi_throw(env, error);
    return NULL;
}

NAPI_MODULE_INIT() {
    const napi_property_descriptor methods[] = {
        {.utf8name = "request", .method = request, .attributes = napi_default_method},
    };
    napi_value constructor;
    if (napi_define_class(env, "JsConfigResolver", NAPI_AUTO_LENGTH, new_resolver,
                          NULL, 1, methods, &constructor) != napi_ok ||
        napi_set_named_property(env, exports, "JsConfigResolver", constructor) != napi_ok) {
        return fail(env, "Could not initialize the configuration binding");
    }
    return exports;
}
