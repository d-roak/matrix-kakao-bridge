# syntax=docker/dockerfile:1.7

# The on-device send helper. Downloading the Android platform means accepting the Android SDK license.
FROM --platform=$BUILDPLATFORM eclipse-temurin:17-jdk-jammy@sha256:96ac8197b2cbc2bb0f9fbcbf91dbb0015f43b3c76a1cb351892da12e7bb91bed AS helper
ADD --checksum=sha256:16fdb74c55e59ae3ef52def135aec713508467bd56d7dabcd8c9be31fa8b20f3 \
	https://dl.google.com/android/repository/platform-34-ext7_r03.zip /sdk/platform.zip
ADD --checksum=sha256:4733945987ee0a840fafc34080b135259e01678412e07212b23f706334290294 \
	https://dl.google.com/android/maven2/com/android/tools/r8/8.5.35/r8-8.5.35.jar /sdk/r8.jar
COPY helper/SendHelper.java /src/
RUN cd /sdk && jar xf platform.zip android-34/android.jar \
	&& javac --release 8 -Werror -Xlint:all,-options -cp android-34/android.jar -d /classes /src/SendHelper.java \
	&& java -cp r8.jar com.android.tools.r8.D8 --release --min-api 34 --lib android-34/android.jar \
		--output /helper.jar /classes/kmb/*.class

FROM rust:1.93.1-slim-bookworm@sha256:5b9332190bb3b9ece73b810cd1f1e9f06343b294ce184bcb067f0747d7d333ea AS build
# make and perl build the vendored OpenSSL used by SQLCipher.
RUN apt-get update && apt-get install -y --no-install-recommends make perl && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src src
RUN cargo build --release --locked

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update && apt-get install -y --no-install-recommends adb ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/matrix-kakao-bridge /usr/local/bin/
COPY --from=helper /helper.jar /opt/kmb/helper.jar
COPY --chmod=0755 deploy/init.sh /opt/kmb/init.sh
RUN install -d -o 65532 -g 65532 -m 0700 /state
# adb needs a writable HOME for any uid; its key lives in the state volume.
ENV HOME=/tmp ADB_VENDOR_KEYS=/state/adbkey
# compose overrides this with KakaoTalk's app uid, which owns the files the bridge reads.
USER 65532:65532
EXPOSE 29318
ENTRYPOINT ["matrix-kakao-bridge"]
