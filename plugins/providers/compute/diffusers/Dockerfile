FROM dhi.io/debian-base:trixie-debian13-dev@sha256:d372d0778e3edf15cf6db8d8ff1c3e81e5a527361e961dabeb74fd56245e87ba AS ffmpeg

# The runtime image has no shell or package manager. Bundle FFmpeg with the libraries it loads
# and point every object at that directory, since some carry their own search path.
# x11-common, an FFmpeg dependency, configures itself with update-rc.d from init-system-helpers.
RUN apt-get update \
    && apt-get install --no-install-recommends -y init-system-helpers \
    && apt-get install --no-install-recommends -y ffmpeg patchelf \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/ffmpeg/bin /opt/ffmpeg/lib /out/state /out/cache \
    && cp /usr/bin/ffmpeg /usr/bin/ffprobe /opt/ffmpeg/bin/ \
    && ldd /usr/bin/ffmpeg /usr/bin/ffprobe | awk '$3 ~ "^/" {print $3}' | sort -u \
        | grep -Ev '/(ld-linux-x86-64|libc|libm|libdl|libpthread|librt|libresolv|libutil)\.so' \
        | xargs cp -Lt /opt/ffmpeg/lib \
    && patchelf --set-rpath /opt/ffmpeg/lib /opt/ffmpeg/bin/* /opt/ffmpeg/lib/* \
    && /opt/ffmpeg/bin/ffmpeg -version > /dev/null

FROM dhi.io/pytorch:2.11.0-cuda12.8-cudnn9-debian13@sha256:1ab3c0b66cc67dc342809e2a7f85399746617491ad93a9edd3cdeec6d4b9ebf0

COPY --from=ffmpeg /opt/ffmpeg/ /opt/ffmpeg/
# New volumes at these paths take the ownership of the unprivileged runtime user.
COPY --from=ffmpeg --chown=65532:65532 /out/state/ /state/
COPY --from=ffmpeg --chown=65532:65532 /out/cache/ /cache/
ENV PATH="/opt/ffmpeg/bin:$PATH"
WORKDIR /app
COPY plugins/providers/compute/diffusers/requirements.txt .
USER 0
RUN ["python", "-m", "pip", "install", "--no-cache-dir", "-r", "requirements.txt"]
USER 65532:65532

COPY plugins/tools/media/ media/
COPY plugins/providers/compute/diffusers/*.py .
COPY plugins/providers/compute/z-image-turbo/*.json profiles/z-image-turbo/
COPY plugins/providers/compute/wan2-1-t2v/*.json profiles/wan2-1-t2v/
ENV PYTHONPATH=/app/media PYTHONDONTWRITEBYTECODE=1 HF_HOME=/cache
EXPOSE 8080
ENTRYPOINT ["python", "connector.py", "--host", "0.0.0.0", "--state", "/state"]
