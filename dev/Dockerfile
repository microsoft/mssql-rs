# Use Ubuntu 24.04 as the base image (system Python 3.12)
FROM mcr.microsoft.com/mirror/docker/library/ubuntu:24.04 AS prerequisites


# Define a build-time argument for the Rust version
ARG RUST_VERSION="ms-1.84"

# Set the argument as an environment variable so it persists
ENV RUST_VERSION=$RUST_VERSION

# Set environment variables
ENV DEBIAN_FRONTEND=noninteractive

# Install prerequisites
RUN apt-get update && apt-get install -y \
    curl \
    wget \
    jq \
    unzip \
    build-essential \
    pkg-config \
    libssl-dev \
    lsb-release \
    python-is-python3 \
    sudo \
    python3-venv \
    python3-pip

# The Noble apt feed does not ship AzureAuth. Use the same version as Jammy.
# Its self-contained .NET runtime still needs the system ICU libraries.
RUN set -eu; \
    version=0.8.6; \
    case "$(dpkg --print-architecture)" in \
      amd64) arch=x64; sha256=83cb4a6f86937b518168042d2b779f41f9993d399936b6c5d2af0f597a8aabca ;; \
      arm64) arch=arm64; sha256=efd5207172da7a97eaea0250c375fe6c4cc1fbcf462527fbf5b726e5ab71f57a ;; \
      *) echo "AzureAuth is not available for $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    curl --fail --silent --show-error --location --retry 3 \
      "https://github.com/AzureAD/microsoft-authentication-cli/releases/download/$version/azureauth-$version-linux-$arch.deb" \
      -o /tmp/azureauth.deb; \
    printf '%s  %s\n' "$sha256" /tmp/azureauth.deb | sha256sum --check; \
    apt-get install -y libicu74 /tmp/azureauth.deb; \
    rm /tmp/azureauth.deb; \
    azureauth ado token --help >/dev/null; \
    python -m venv /tmp/check-python; \
    /tmp/check-python/bin/python -c 'import sys; assert sys.version_info >= (3, 11)'; \
    rm -rf /tmp/check-python

FROM prerequisites AS development

# Switch to the new user
COPY ./install-msrustup.sh /tmp/install-msrustup.sh

RUN --mount=type=secret,id=MSRUSTUP_ACCESS_TOKEN,env=MSRUSTUP_ACCESS_TOKEN \
    # Read the secret from the mounted location and set it as an environment variable
    # The environment variable is used by the install-msrustup.sh script
    # to authenticate with the feed to download the msrustup binary.
    set -eux; \
    # export MSRUSTUP_ACCESS_TOKEN=$(cat /run/secrets/MSRUSTUP_ACCESS_TOKEN) && \
    # Download and install msrustup
    # The install-msrustup.sh script uses the MSRUSTUP_ACCESS_TOKEN environment variable
    # and the script was downloaded from  
    # https://aka.ms/install-msrustup.sh
    /tmp/install-msrustup.sh  && \
    # Pre-install the toolchain.
    ./msrustup toolchain install $RUST_VERSION && \
    # Reload the bashrc to make the changes effective
    # . $HOME/.bashrc && \
    # These plugins take time to install, hence baking them
    # into the image itself.
    # The drawback is that the plugins will need to be updated manually if needed.
    # TODO: The build inside the container could initiate a plugin update.
    export PATH="$HOME/.cargo/bin:$PATH" && \
    /root/.cargo/bin/cargo install cargo-llvm-cov cargo-nextest maturin

# Add ~/.cargo/bin to PATH
ENV PATH="/home/tdsxdev/.cargo/bin:${PATH}"

# Set working directory to user's home
WORKDIR /src

CMD ["tail", "-f", "/dev/null"]
