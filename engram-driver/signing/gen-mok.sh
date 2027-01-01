#!/bin/bash
# gen-mok.sh — Generate a MOK key pair and enroll it for Secure Boot module signing.
#
# After running this script you MUST reboot and complete enrollment in the
# UEFI/shim MOK manager (blue screen at boot: "Enroll MOK" → enter the
# password you chose here).
#
# Usage: sudo bash signing/gen-mok.sh
#
set -e

DIR="$(cd "$(dirname "$0")" && pwd)"
KEY="$DIR/engram-mok.priv"
CERT="$DIR/engram-mok.der"
PEM="$DIR/engram-mok.pem"

if [ -f "$KEY" ] && [ -f "$CERT" ]; then
    echo "Key pair already exists at:"
    echo "  Private: $KEY"
    echo "  Cert:    $CERT"
    echo "If you need to regenerate, delete both files first."
    exit 0
fi

echo "=== Generating MOK signing key pair ==="

# Generate RSA-2048 key + self-signed X.509 certificate
openssl req -new -x509 \
    -newkey rsa:2048 \
    -keyout "$KEY" \
    -outform DER \
    -out "$CERT" \
    -nodes \
    -days 36500 \
    -subj "/CN=Engram Kernel Module Signing Key/"

# Also save PEM for inspection
openssl x509 -inform DER -in "$CERT" -out "$PEM"

chmod 600 "$KEY"
echo
echo "Key pair generated:"
echo "  Private: $KEY"
echo "  Cert:    $CERT"
echo

# Enroll the certificate
echo "=== Enrolling certificate with mokutil ==="
echo "You will be asked to set a one-time enrollment password."
echo "Remember this password — you'll need it at the next reboot."
echo
mokutil --import "$CERT"

echo
echo "=== IMPORTANT ==="
echo "Reboot now. At the blue MOK manager screen:"
echo "  1. Select 'Enroll MOK'"
echo "  2. Select 'Continue'"
echo "  3. Select 'Yes'"
echo "  4. Enter the password you just set"
echo "  5. Select 'Reboot'"
echo
echo "After reboot, verify enrollment with:"
echo "  mokutil --list-enrolled | grep Engram"
echo
echo "Then you can sign and load the module:"
echo "  cd /home/neindev8/Documentos/engram-driver"
echo "  sudo make sign"
echo "  sudo make test"
