cmake_minimum_required(VERSION 3.19)
project(datadog_profiling_ffi_examples LANGUAGES C CXX)

find_package(Datadog REQUIRED)

set(VCRUNTIME_LINK_TYPE DLL CACHE STRING "Specify the Runtime Library to use when compiling with MSVC")
set(CMAKE_EXPORT_COMPILE_COMMANDS on)

function(set_vcruntime_link_type binary link_type)
  if (CMAKE_CXX_COMPILER_ID MATCHES "MSVC")
    if (link_type STREQUAL "DLL")
      set_property(TARGET ${binary} PROPERTY MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>DLL")
    else()
      set_property(TARGET ${binary} PROPERTY MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
    endif()
  endif()
endfunction()

# Uncomment to debug build commands
# set(CMAKE_VERBOSE_MAKEFILE ON)

if (MSVC)
    # warning level 4 and treat warnings as errors
    # /wd4201: suppress nameless struct/union warning used in generated common.h
    add_compile_options(/W4 /WX /wd4201)
else()
    add_compile_options(-Wall -Wextra -Werror)
endif()

add_executable(exporter exporter.cpp)
# needed for designated initializers
target_compile_features(exporter PRIVATE cxx_std_20)
target_link_libraries(exporter PRIVATE Datadog::Profiling)
set_vcruntime_link_type(exporter ${VCRUNTIME_LINK_TYPE})

if(MSVC)
  target_compile_definitions(exporter PUBLIC _CRT_SECURE_NO_WARNINGS)
endif()

if(NOT WIN32)
  add_executable(exporter_manager exporter_manager.c)
  target_link_libraries(exporter_manager PRIVATE Datadog::Profiling)
endif()

add_executable(crashinfo crashinfo.cpp)
# needed for designated initializers
target_compile_features(crashinfo PRIVATE cxx_std_20)
target_link_libraries(crashinfo PRIVATE Datadog::Profiling)

add_executable(profile_intern profile_intern.cpp)
# needed for designated initializers
target_compile_features(profile_intern PRIVATE cxx_std_20)
target_link_libraries(profile_intern PRIVATE Datadog::Profiling)

add_executable(profiles profiles.c)
target_link_libraries(profiles PRIVATE Datadog::Profiling)
set_vcruntime_link_type(profiles ${VCRUNTIME_LINK_TYPE})

add_executable(custom_profile_types custom_profile_types.c)
target_link_libraries(custom_profile_types PRIVATE Datadog::Profiling)
set_vcruntime_link_type(custom_profile_types ${VCRUNTIME_LINK_TYPE})

if(BUILD_SYMBOLIZER)
  add_executable(symbolizer symbolizer.cpp)
  target_link_libraries(symbolizer PRIVATE Datadog::Profiling)
  set_vcruntime_link_type(symbolizer ${VCRUNTIME_LINK_TYPE})
endif()

add_executable(telemetry telemetry.c)
target_link_libraries(telemetry PRIVATE Datadog::Profiling)
set_vcruntime_link_type(telemetry ${VCRUNTIME_LINK_TYPE})

add_executable(telemetry_metrics telemetry_metrics.c)
target_link_libraries(telemetry_metrics PRIVATE Datadog::Profiling)
set_vcruntime_link_type(telemetry_metrics ${VCRUNTIME_LINK_TYPE})

add_executable(telemetry_shared_runtime telemetry_shared_runtime.c)
target_link_libraries(telemetry_shared_runtime PRIVATE Datadog::Profiling)
set_vcruntime_link_type(telemetry_shared_runtime ${VCRUNTIME_LINK_TYPE})

if(NOT WIN32)
  add_executable(crashtracking crashtracking.c)
  target_link_libraries(crashtracking PRIVATE Datadog::Profiling)

  add_executable(crashtracking_unhandled_exception crashtracking_unhandled_exception.c)
  target_link_libraries(crashtracking_unhandled_exception PRIVATE Datadog::Profiling)

  add_executable(crashtracking_signal_filter crashtracking_signal_filter.c)
  target_link_libraries(crashtracking_signal_filter PRIVATE Datadog::Profiling)
  # Check that the crashtracker header builds as strict C11 (no compiler extensions).
  set_target_properties(crashtracking_signal_filter PROPERTIES
    C_STANDARD 11 C_STANDARD_REQUIRED ON C_EXTENSIONS OFF)
endif()

add_executable(trace_exporter trace_exporter.c)
target_link_libraries(trace_exporter PRIVATE Datadog::Profiling)
set_vcruntime_link_type(trace_exporter ${VCRUNTIME_LINK_TYPE})

add_executable(array_queue array_queue.cpp)
target_compile_features(array_queue PRIVATE cxx_std_20)
target_link_libraries(array_queue PRIVATE Datadog::Profiling)
set_vcruntime_link_type(array_queue ${VCRUNTIME_LINK_TYPE})

add_executable(library_config library_config.c)
target_link_libraries(library_config PRIVATE Datadog::Profiling)
set_vcruntime_link_type(library_config ${VCRUNTIME_LINK_TYPE})

if(MSVC)
  target_compile_definitions(library_config PRIVATE _CRT_SECURE_NO_WARNINGS)
endif()

add_executable(ddsketch ddsketch.c)
target_link_libraries(ddsketch PRIVATE Datadog::Profiling)
set_vcruntime_link_type(ddsketch ${VCRUNTIME_LINK_TYPE})

add_executable(ffe ffe.c)
target_link_libraries(ffe PRIVATE Datadog::Profiling)
set_vcruntime_link_type(ffe ${VCRUNTIME_LINK_TYPE})

add_executable(http_client http_client.c)
target_link_libraries(http_client PRIVATE Datadog::Profiling)
set_vcruntime_link_type(http_client ${VCRUNTIME_LINK_TYPE})

add_executable(remote_config remote_config.c)
target_link_libraries(remote_config PRIVATE Datadog::Profiling)
set_vcruntime_link_type(remote_config ${VCRUNTIME_LINK_TYPE})

add_executable(trace_semantics trace_semantics.c)
target_link_libraries(trace_semantics PRIVATE Datadog::Profiling)
set_vcruntime_link_type(trace_semantics ${VCRUNTIME_LINK_TYPE})
if(NOT MSVC)
  # Check that the trace semantics header builds as strict C11 (no compiler extensions).
  set_target_properties(trace_semantics PROPERTIES
    C_STANDARD 11 C_STANDARD_REQUIRED ON C_EXTENSIONS OFF)
endif()

if(MSVC)
  target_compile_definitions(ffe PRIVATE _CRT_SECURE_NO_WARNINGS)
endif()

add_executable(ffe_dependencies ffe_dependencies.c)
target_link_libraries(ffe_dependencies PRIVATE Datadog::Profiling)

# The OTel thread context FFI is Linux-only.
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
  add_executable(otel_thread_ctx otel_thread_ctx.c)
  target_link_libraries(otel_thread_ctx PRIVATE Datadog::Profiling)
endif()
set_vcruntime_link_type(ffe_dependencies ${VCRUNTIME_LINK_TYPE})
