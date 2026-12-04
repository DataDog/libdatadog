// Copyright 2021-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

pub use macros::*;
#[allow(clippy::redundant_closure_call)]
#[allow(clippy::missing_safety_doc)]
#[allow(unused_parens)]
#[allow(clippy::double_parens)]
mod macros {
    use ffi::slice::AsBytes;
    use libdd_common_ffi as ffi;
    use libdd_telemetry::worker::TelemetryWorkerBuilder;
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_application_service_version(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_service_version(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_application_env(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_env(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_application_runtime_name(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_runtime_name(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_application_runtime_version(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_runtime_version(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_application_runtime_patches(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_runtime_patches(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_host_container_id(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_container_id(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_host_os(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_os(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_host_kernel_name(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_kernel_name(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_host_kernel_release(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_kernel_release(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_host_kernel_version(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_kernel_version(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_runtime_id(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_runtime_id(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_session_id(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_session_id(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_parent_session_id(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_parent_session_id(match (|s: ffi::CharSlice| -> Result<_, String> {
            Ok(Some(s.to_utf8_lossy().into_owned()))
        })(param)
        {
            Ok(o) => o,
            Err(e) => {
                return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                    ({ std::fmt::format(format_args!("{0:?}", e)) }),
                ));
            }
        });
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_root_session_id(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        telemetry_builder.set_root_session_id(
            match (|s: ffi::CharSlice| -> Result<_, String> {
                Ok(Some(s.to_utf8_lossy().into_owned()))
            })(param)
            {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[repr(C)]
    #[allow(dead_code)]
    pub enum TelemetryWorkerBuilderStrProperty {
        ApplicationServiceVersion,
        ApplicationEnv,
        ApplicationRuntimeName,
        ApplicationRuntimeVersion,
        ApplicationRuntimePatches,
        HostContainerId,
        HostOs,
        HostKernelName,
        HostKernelRelease,
        HostKernelVersion,
        RuntimeId,
        SessionId,
        ParentSessionId,
        RootSessionId,
    }
    #[unsafe(no_mangle)]
    /**
     Sets a property from it's string value.

     Available properties:

     * application.service_version

     * application.env

     * application.runtime_name

     * application.runtime_version

     * application.runtime_patches

     * host.container_id

     * host.os

     * host.kernel_name

     * host.kernel_release

     * host.kernel_version

     * runtime_id

     * session_id

     * parent_session_id

     * root_session_id

    */
    pub unsafe extern "C" fn ddog_telemetry_builder_with_property_str(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        property: TelemetryWorkerBuilderStrProperty,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        use TelemetryWorkerBuilderStrProperty::*;
        match property {
            ApplicationServiceVersion => {
                telemetry_builder.set_service_version(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            ApplicationEnv => {
                telemetry_builder.set_env(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            ApplicationRuntimeName => {
                telemetry_builder.set_runtime_name(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            ApplicationRuntimeVersion => {
                telemetry_builder.set_runtime_version(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            ApplicationRuntimePatches => {
                telemetry_builder.set_runtime_patches(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            HostContainerId => {
                telemetry_builder.set_container_id(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            HostOs => {
                telemetry_builder.set_os(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            HostKernelName => {
                telemetry_builder.set_kernel_name(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            HostKernelRelease => {
                telemetry_builder.set_kernel_release(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            HostKernelVersion => {
                telemetry_builder.set_kernel_version(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            RuntimeId => {
                telemetry_builder.set_runtime_id(match (|s: ffi::CharSlice| -> Result<_, String> {
                    Ok(Some(s.to_utf8_lossy().into_owned()))
                })(param)
                {
                    Ok(o) => o,
                    Err(e) => {
                        return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                            ({ std::fmt::format(format_args!("{0:?}", e)) }),
                        ));
                    }
                });
            }
            SessionId => {
                telemetry_builder.set_session_id(match (|s: ffi::CharSlice| -> Result<_, String> {
                    Ok(Some(s.to_utf8_lossy().into_owned()))
                })(param)
                {
                    Ok(o) => o,
                    Err(e) => {
                        return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                            ({ std::fmt::format(format_args!("{0:?}", e)) }),
                        ));
                    }
                });
            }
            ParentSessionId => {
                telemetry_builder.set_parent_session_id(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            RootSessionId => {
                telemetry_builder.set_root_session_id(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
        }
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    /**
     Sets a property from it's string value.

     Available properties:

     * application.service_version

     * application.env

     * application.runtime_name

     * application.runtime_version

     * application.runtime_patches

     * host.container_id

     * host.os

     * host.kernel_name

     * host.kernel_release

     * host.kernel_version

     * runtime_id

     * session_id

     * parent_session_id

     * root_session_id

    */
    pub unsafe extern "C" fn ddog_telemetry_builder_with_str_named_property(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        property: ffi::CharSlice,
        param: ffi::CharSlice,
    ) -> ffi::MaybeError {
        let property = match property.try_to_utf8() {
            Ok(o) => o,
            Err(e) => {
                return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                    ({ std::fmt::format(format_args!("{0:?}", e)) }),
                ));
            }
        };
        match property {
            "application.service_version" => {
                telemetry_builder.set_service_version(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "application.env" => {
                telemetry_builder.set_env(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "application.runtime_name" => {
                telemetry_builder.set_runtime_name(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "application.runtime_version" => {
                telemetry_builder.set_runtime_version(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "application.runtime_patches" => {
                telemetry_builder.set_runtime_patches(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "host.container_id" => {
                telemetry_builder.set_container_id(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "host.os" => {
                telemetry_builder.set_os(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "host.kernel_name" => {
                telemetry_builder.set_kernel_name(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "host.kernel_release" => {
                telemetry_builder.set_kernel_release(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "host.kernel_version" => {
                telemetry_builder.set_kernel_version(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "runtime_id" => {
                telemetry_builder.set_runtime_id(match (|s: ffi::CharSlice| -> Result<_, String> {
                    Ok(Some(s.to_utf8_lossy().into_owned()))
                })(param)
                {
                    Ok(o) => o,
                    Err(e) => {
                        return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                            ({ std::fmt::format(format_args!("{0:?}", e)) }),
                        ));
                    }
                });
            }
            "session_id" => {
                telemetry_builder.set_session_id(match (|s: ffi::CharSlice| -> Result<_, String> {
                    Ok(Some(s.to_utf8_lossy().into_owned()))
                })(param)
                {
                    Ok(o) => o,
                    Err(e) => {
                        return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                            ({ std::fmt::format(format_args!("{0:?}", e)) }),
                        ));
                    }
                });
            }
            "parent_session_id" => {
                telemetry_builder.set_parent_session_id(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            "root_session_id" => {
                telemetry_builder.set_root_session_id(
                    match (|s: ffi::CharSlice| -> Result<_, String> {
                        Ok(Some(s.to_utf8_lossy().into_owned()))
                    })(param)
                    {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            _ => return ffi::MaybeError::None,
        }
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn ddog_telemetry_builder_with_bool_config_telemetry_debug_logging_enabled(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        param: bool,
    ) -> ffi::MaybeError {
        telemetry_builder.set_debug_logging_enabled(
            match (|b: bool| -> Result<_, String> { Ok(b) })(param) {
                Ok(o) => o,
                Err(e) => {
                    return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                        ({ std::fmt::format(format_args!("{0:?}", e)) }),
                    ));
                }
            },
        );
        ffi::MaybeError::None
    }
    #[repr(C)]
    #[allow(dead_code)]
    pub enum TelemetryWorkerBuilderBoolProperty {
        ConfigTelemetryDebugLoggingEnabled,
    }
    #[unsafe(no_mangle)]
    /**
     Sets a property from it's string value.

     Available properties:

     * config.telemetry_debug_logging_enabled

    */
    pub unsafe extern "C" fn ddog_telemetry_builder_with_property_bool(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        property: TelemetryWorkerBuilderBoolProperty,
        param: bool,
    ) -> ffi::MaybeError {
        use TelemetryWorkerBuilderBoolProperty::*;
        match property {
            ConfigTelemetryDebugLoggingEnabled => {
                telemetry_builder.set_debug_logging_enabled(
                    match (|b: bool| -> Result<_, String> { Ok(b) })(param) {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
        }
        ffi::MaybeError::None
    }
    #[unsafe(no_mangle)]
    /**
     Sets a property from it's string value.

     Available properties:

     * config.telemetry_debug_logging_enabled

    */
    pub unsafe extern "C" fn ddog_telemetry_builder_with_bool_named_property(
        telemetry_builder: &mut TelemetryWorkerBuilder,
        property: ffi::CharSlice,
        param: bool,
    ) -> ffi::MaybeError {
        let property = match property.try_to_utf8() {
            Ok(o) => o,
            Err(e) => {
                return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                    ({ std::fmt::format(format_args!("{0:?}", e)) }),
                ));
            }
        };
        match property {
            "config.telemetry_debug_logging_enabled" => {
                telemetry_builder.set_debug_logging_enabled(
                    match (|b: bool| -> Result<_, String> { Ok(b) })(param) {
                        Ok(o) => o,
                        Err(e) => {
                            return ffi::MaybeError::Some(libdd_common_ffi::Error::from(
                                ({ std::fmt::format(format_args!("{0:?}", e)) }),
                            ));
                        }
                    },
                );
            }
            _ => return ffi::MaybeError::None,
        }
        ffi::MaybeError::None
    }
}
