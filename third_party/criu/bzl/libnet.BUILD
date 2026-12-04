load("@rules_cc//cc:defs.bzl", "cc_library")

package(default_visibility = ["//visibility:public"])

licenses(["notice"])

OTHER_LINK_LAYERS = [
    "src/libnet_dll.c",
    "src/libnet_link_bpf.c",
    "src/libnet_link_dlpi.c",
    "src/libnet_link_nit.c",
    "src/libnet_link_none.c",
    "src/libnet_link_pf.c",
    "src/libnet_link_snit.c",
    "src/libnet_link_snoop.c",
    "src/libnet_link_win32.c",
]

cc_library(
    name = "libnet",
    srcs = glob(
        ["src/*.c"],
        exclude = OTHER_LINK_LAYERS,
    ) + [
        "include/config.h",
        "include/gnuc.h",
        "src/common.h",
    ],
    hdrs = glob(["include/libnet/*.h"]) + ["include/libnet.h"],
    copts = ["-w"],
    includes = ["include"],
    local_defines = ["HAVE_CONFIG_H"],
    target_compatible_with = ["@platforms//os:linux"],
)
