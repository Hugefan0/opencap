/*
 * A small IEC 60870-5-104 controlled station for the opentag tests (a TEST PEER, run as a separate process).
 *
 * This file is written for opentag and only calls the public API of lib60870-C. lib60870 is GPL-3.0: it is cloned,
 * built and linked into this one test executable in CI (.github/workflows/iec104-peer.yml, build.sh), the executable
 * is never distributed, and nothing of lib60870 is linked into, vendored in or copied into opentag.
 *
 *   iec104-peer <port> [tls <authority> <certificate> <key> <12|13>]
 *
 * All its connections are one redundancy group: the one started last has data transfer. With `tls` it wants a certificate
 * that the authority signed from the client too.
 * Station 1: floats (good, IV, NT, with CP56Time2a and with CP24Time2a), a double point, a step position, a normalised
 * and a scaled value, a bitstring, a single point with SB and BL, and a counter (served on counter interrogation).
 * Station 2: one float. Any other common address is answered with cause 46. Every message received is logged to
 * stdout as "RCVD: <hex>" so that the test can check that only interrogations arrived; a command, a clock
 * synchronisation or a reset prints "FORBIDDEN <type>". Once a second IOA 100 is sent spontaneously.
 */
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cs104_slave.h"
#include "hal_thread.h"
#include "hal_time.h"
#include "tls_config.h"

static volatile bool running = true;

static void stop(int sig)
{
    (void)sig;
    running = false;
}

static void raw(void* parameter, IMasterConnection connection, uint8_t* msg, int size, bool sent)
{
    (void)parameter;
    (void)connection;
    flockfile(stdout); /* every connection has a thread */
    printf("%s", sent ? "SENT: " : "RCVD: ");
    for (int i = 0; i < size; i++)
        printf("%02x", msg[i]);
    printf("\n");
    fflush(stdout);
    funlockfile(stdout);
}

static bool forbidden(void* parameter, IMasterConnection connection, CS101_ASDU asdu)
{
    (void)parameter;
    (void)connection;
    printf("FORBIDDEN %d\n", (int)CS101_ASDU_getTypeID(asdu));
    fflush(stdout);
    return false;
}

static bool clock_sync(void* parameter, IMasterConnection connection, CS101_ASDU asdu, CP56Time2a time)
{
    (void)parameter;
    (void)connection;
    (void)asdu;
    (void)time;
    printf("FORBIDDEN 103\n");
    fflush(stdout);
    return false;
}

static CS101_ASDU new_asdu(IMasterConnection c, CS101_CauseOfTransmission cot, int oa, int ca)
{
    return CS101_ASDU_create(IMasterConnection_getApplicationLayerParameters(c), false, cot, oa, ca, false, false);
}

static void add(CS101_ASDU a, InformationObject io)
{
    CS101_ASDU_addInformationObject(a, io);
    InformationObject_destroy(io);
}

static void send(IMasterConnection c, CS101_ASDU a)
{
    IMasterConnection_sendASDU(c, a);
    CS101_ASDU_destroy(a);
}

/* 2026-06-15 12:30:01.500 UTC */
#define STAMP_MS 1781526601500ULL

static void station_one(IMasterConnection c, int oa)
{
    struct sCP56Time2a t56;
    struct sCP24Time2a t24;
    CP56Time2a_createFromMsTimestamp(&t56, STAMP_MS);
    memset(&t24, 0, sizeof t24);
    CP24Time2a_setMinute(&t24, 30);
    CP24Time2a_setSecond(&t24, 1);
    CP24Time2a_setMillisecond(&t24, 500);
    CS101_CauseOfTransmission gi = CS101_COT_INTERROGATED_BY_STATION;
    CS101_ASDU a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)MeasuredValueShort_create(NULL, 100, 231.5f, IEC60870_QUALITY_GOOD));
    add(a, (InformationObject)MeasuredValueShort_create(NULL, 101, 1.0f, IEC60870_QUALITY_INVALID));
    add(a, (InformationObject)MeasuredValueShort_create(NULL, 102, 2.0f, IEC60870_QUALITY_NON_TOPICAL));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)MeasuredValueShortWithCP56Time2a_create(NULL, 103, 3.25f, IEC60870_QUALITY_GOOD, &t56));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)MeasuredValueShortWithCP24Time2a_create(NULL, 110, 4.5f, IEC60870_QUALITY_GOOD, &t24));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)DoublePointInformation_create(NULL, 104, IEC60870_DOUBLE_POINT_ON, IEC60870_QUALITY_GOOD));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)StepPositionInformation_create(NULL, 105, -5, false, IEC60870_QUALITY_GOOD));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)MeasuredValueNormalized_create(NULL, 106, 0.5f, IEC60870_QUALITY_GOOD));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)MeasuredValueScaled_create(NULL, 107, -1234, IEC60870_QUALITY_GOOD));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)BitString32_createEx(NULL, 108, 0xDEADBEEF, IEC60870_QUALITY_GOOD));
    send(c, a);
    a = new_asdu(c, gi, oa, 1);
    add(a, (InformationObject)SinglePointInformation_create(NULL, 109, true,
                                                            IEC60870_QUALITY_SUBSTITUTED | IEC60870_QUALITY_BLOCKED));
    send(c, a);
}

static bool interrogation(void* parameter, IMasterConnection c, CS101_ASDU asdu, uint8_t qoi)
{
    (void)parameter;
    int ca = CS101_ASDU_getCA(asdu);
    int oa = CS101_ASDU_getOA(asdu);
    if (ca != 1 && ca != 2) {
        CS101_ASDU_setCOT(asdu, CS101_COT_UNKNOWN_CA);
        CS101_ASDU_setNegative(asdu, true);
        IMasterConnection_sendASDU(c, asdu);
        return true;
    }
    IMasterConnection_sendACT_CON(c, asdu, false);
    if (qoi == 20) {
        if (ca == 1) {
            station_one(c, oa);
        }
        else {
            CS101_ASDU a = new_asdu(c, CS101_COT_INTERROGATED_BY_STATION, oa, 2);
            add(a, (InformationObject)MeasuredValueShort_create(NULL, 1, 7.0f, IEC60870_QUALITY_GOOD));
            send(c, a);
        }
    }
    IMasterConnection_sendACT_TERM(c, asdu);
    return true;
}

static bool counters(void* parameter, IMasterConnection c, CS101_ASDU asdu, QualifierOfCIC qcc)
{
    (void)parameter;
    int ca = CS101_ASDU_getCA(asdu);
    int oa = CS101_ASDU_getOA(asdu);
    printf("COUNTER qcc=%d\n", (int)qcc);
    fflush(stdout);
    if (ca != 1) {
        CS101_ASDU_setCOT(asdu, CS101_COT_UNKNOWN_CA);
        CS101_ASDU_setNegative(asdu, true);
        IMasterConnection_sendASDU(c, asdu);
        return true;
    }
    IMasterConnection_sendACT_CON(c, asdu, false);
    struct sBinaryCounterReading bcr;
    BinaryCounterReading_create(&bcr, 123456, 3, false, false, false);
    CS101_ASDU a = new_asdu(c, CS101_COT_REQUESTED_BY_GENERAL_COUNTER, oa, 1);
    add(a, (InformationObject)IntegratedTotals_create(NULL, 200, &bcr));
    send(c, a);
    IMasterConnection_sendACT_TERM(c, asdu);
    return true;
}

/* tls <authority> <certificate> <key> <12|13>: files (PEM), and the one version of TLS that is spoken */
static TLSConfiguration tls_files(char** arg)
{
    TLSConfiguration tls = TLSConfiguration_create();
    TLSConfigVersion version = strcmp(arg[3], "13") == 0 ? TLS_VERSION_TLS_1_3 : TLS_VERSION_TLS_1_2;
    TLSConfiguration_setMinTlsVersion(tls, version);
    TLSConfiguration_setMaxTlsVersion(tls, version);
    TLSConfiguration_setChainValidation(tls, true);
    TLSConfiguration_setAllowOnlyKnownCertificates(tls, false);
    TLSConfiguration_setMinimumKeyLength(tls, 256); /* its default is made for RSA and refuses P-256 */
    if (!TLSConfiguration_addCACertificateFromFile(tls, arg[0]) || !TLSConfiguration_setOwnCertificateFromFile(tls, arg[1]) ||
        !TLSConfiguration_setOwnKeyFromFile(tls, arg[2], NULL)) {
        fprintf(stderr, "cannot read the files of the certificates\n");
        exit(2);
    }
    return tls;
}

int main(int argc, char** argv)
{
    if (argc < 2) {
        fprintf(stderr, "usage: %s <port> [tls <authority> <certificate> <key> <12|13>]\n", argv[0]);
        return 2;
    }
    signal(SIGINT, stop);
    signal(SIGTERM, stop);
    CS104_Slave slave =
        argc == 7 ? CS104_Slave_createSecure(10, 10, tls_files(argv + 3)) : CS104_Slave_create(10, 10);
    CS104_Slave_setLocalAddress(slave, "127.0.0.1");
    CS104_Slave_setLocalPort(slave, atoi(argv[1]));
    CS104_Slave_setServerMode(slave, CS104_MODE_SINGLE_REDUNDANCY_GROUP);
    CS104_Slave_setInterrogationHandler(slave, interrogation, NULL);
    CS104_Slave_setCounterInterrogationHandler(slave, counters, NULL);
    CS104_Slave_setClockSyncHandler(slave, clock_sync, NULL);
    CS104_Slave_setASDUHandler(slave, forbidden, NULL);
    CS104_Slave_setRawMessageHandler(slave, raw, NULL);
    CS104_Slave_start(slave);
    if (!CS104_Slave_isRunning(slave)) {
        fprintf(stderr, "cannot listen on port %s\n", argv[1]);
        return 1;
    }
    printf("listening on 127.0.0.1:%s\n", argv[1]);
    fflush(stdout);
    CS101_AppLayerParameters params = CS104_Slave_getAppLayerParameters(slave);
    float value = 231.5f;
    uint64_t last = 0;
    while (running) {
        uint64_t now = Hal_getMonotonicTimeInMs();
        if (now >= last + 1000) {
            last = now;
            value += 1.0f;
            CS101_ASDU a = CS101_ASDU_create(params, false, CS101_COT_SPONTANEOUS, 0, 1, false, false);
            add(a, (InformationObject)MeasuredValueShort_create(NULL, 100, value, IEC60870_QUALITY_GOOD));
            CS104_Slave_enqueueASDU(slave, a);
            CS101_ASDU_destroy(a);
        }
        Thread_sleep(10);
    }
    CS104_Slave_stop(slave);
    CS104_Slave_destroy(slave);
    return 0;
}
