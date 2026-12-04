load("@com_google_protobuf//bazel:cc_proto_library.bzl", "cc_proto_library")
load("@com_google_protobuf//bazel:proto_library.bzl", "proto_library")
load("@rules_cc//cc:defs.bzl", "cc_binary", "cc_library")

package(default_visibility = ["//visibility:public"])

licenses(["notice"])

cc_library(
    name = "protobuf_c",
    srcs = ["protobuf-c/protobuf-c.c"],
    hdrs = ["protobuf-c/protobuf-c.h"],
    includes = ["."],
)

proto_library(
    name = "protobuf_c_proto",
    srcs = ["protobuf-c/protobuf-c.proto"],
    deps = ["@com_google_protobuf//:descriptor_proto"],
)

cc_proto_library(
    name = "protobuf_c_cc_proto",
    deps = [":protobuf_c_proto"],
)

cc_library(
    name = "protoc_gen_c_lib",
    srcs = glob([
        "protoc-gen-c/*.cc",
        "protoc-gen-c/*.h",
    ]),
    copts = ["-w"],
    includes = [
        ".",
        "protobuf-c",
    ],
    local_defines = ['PACKAGE_STRING=\\"protobuf-c\\ 1.5.2\\"'],
    deps = [
        ":protobuf_c",
        ":protobuf_c_cc_proto",
        "@com_google_protobuf//:protoc_lib",
    ],
)

cc_binary(
    name = "protoc-gen-c",
    deps = [":protoc_gen_c_lib"],
)
