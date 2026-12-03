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

static bool read_bytes(napi_env env, napi_value input, ddog_ByteSlice *slice) {
    napi_value backing;
    bool is_buffer;
    bool is_array_buffer;
    void *bytes;
    size_t length;
    if (napi_is_buffer(env, input, &is_buffer) != napi_ok || !is_buffer ||
        napi_get_typedarray_info(env, input, NULL, NULL, NULL, &backing, NULL) != napi_ok ||
        napi_is_arraybuffer(env, backing, &is_array_buffer) != napi_ok || !is_array_buffer ||
        napi_get_buffer_info(env, input, &bytes, &length) != napi_ok || length > PTRDIFF_MAX) {
        return false;
    }
    *slice = (ddog_ByteSlice){.ptr = bytes, .len = length};
    return true;
}

struct host_callback {
    napi_env env;
    napi_value function;
};

static ddog_ByteSlice call_host(void *context, ddog_ByteSlice effect) {
    const struct host_callback *host = context;
    napi_env env = host->env;
    napi_value receiver;
    napi_value input;
    napi_value reply;
    napi_valuetype type;
    if (napi_get_undefined(env, &receiver) != napi_ok ||
        napi_create_buffer_copy(env, effect.len, effect.ptr, NULL, &input) != napi_ok ||
        napi_call_function(env, receiver, host->function, 1, &input, &reply) != napi_ok ||
        napi_typeof(env, reply, &type) != napi_ok || type == napi_undefined) {
        return (ddog_ByteSlice){0};
    }
    ddog_ByteSlice bytes;
    if (!read_bytes(env, reply, &bytes)) {
        fail(env, "Expected an unshared configuration callback Buffer");
        return (ddog_ByteSlice){0};
    }
    return bytes;
}

static napi_value request(napi_env env, napi_callback_info info) {
    size_t count = 2;
    napi_value args[2];
    napi_value self;
    bool tagged;
    void *resolver;
    ddog_ByteSlice bytes;
    if (napi_get_cb_info(env, info, &count, args, &self, NULL) != napi_ok || count == 0 ||
        napi_check_object_type_tag(env, self, &resolver_tag, &tagged) != napi_ok ||
        !tagged ||
        napi_unwrap(env, self, &resolver) != napi_ok ||
        !read_bytes(env, args[0], &bytes)) {
        return fail(env, "Expected a config resolver and an unshared request Buffer");
    }

    struct ddog_StringWrapperResult reply;
    if (count == 1) {
        reply = ddog_config_core_request(resolver, bytes);
    } else {
        napi_valuetype type;
        if (napi_typeof(env, args[1], &type) != napi_ok || type != napi_function) {
            return fail(env, "Expected a configuration callback");
        }
        struct host_callback host = {.env = env, .function = args[1]};
        reply = ddog_config_core_run(resolver, bytes, call_host, &host);
    }
    bool pending = false;
    napi_is_exception_pending(env, &pending);
    if (reply.tag == DDOG_STRING_WRAPPER_RESULT_OK) {
        if (pending) {
            ddog_StringWrapper_drop(&reply.ok);
            return NULL;
        }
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

    if (pending) {
        ddog_Error_drop(&reply.err);
        return NULL;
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
