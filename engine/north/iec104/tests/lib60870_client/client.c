/*
 * An IEC 60870-5-104 controlling station (a master) for the opentag tests: a TEST CLIENT, run as a separate process.
 *
 * This file is written for opentag and only calls the public API of lib60870-C. lib60870 is GPL-3.0: it is cloned, built
 * and linked into this one test executable in CI (.github/workflows/iec104-peer.yml, build.sh), the executable is never
 * distributed, and nothing of lib60870 is linked into, vendored in or copied into opentag.
 *
 *   iec104-client <host> <port> <ca> <wait ms> [tls <authority> <certificate> <key> <12|13>]
 *
 * It starts data transfer, sends a general interrogation, a counter interrogation (FRZ 0), a read command, then every
 * kind of command lib60870 can frame (single, double, step, the three set points, bitstring, clock synchronisation,
 * reset process, test) and waits for the answer to each, then stays for <wait ms> printing everything the server sends
 * (spontaneous data), and stops data transfer. Before that it opens a second connection, as a control centre with two
 * networks does, starts data transfer there and interrogates: what arrives over it has SECOND before the line.
 * One line on stdout per event:
 *
 *   STARTDT_CON | GI_DONE | CI_DONE | READ_DONE | COMMANDS_DONE | STOPDT_CON | DONE
 *   CMD <name> type=<id> answered=<0|1> cot=<cause> neg=<0|1>
 *   ASDU type=<id> cot=<cause> ca=<ca> oa=<oa> neg=<0|1> test=<0|1> n=<objects>
 *   OBJ ioa=<ioa> value=<v> q=0x<quality> [time_ms=<epoch ms> time_iv=<0|1> time_su=<0|1>]
 *
 * Exit code 0 when every step ran (what the server answered is the test's business).
 */
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cs104_connection.h"
#include "hal_thread.h"
#include "hal_time.h"
#include "tls_config.h"

static pthread_mutex_t out_lock = PTHREAD_MUTEX_INITIALIZER;

#define SAY(...)                                                                                                       \
    do {                                                                                                               \
        pthread_mutex_lock(&out_lock);                                                                                 \
        printf(__VA_ARGS__);                                                                                           \
        printf("\n");                                                                                                  \
        fflush(stdout);                                                                                                \
        pthread_mutex_unlock(&out_lock);                                                                               \
    } while (0)

static volatile int count[256][64];     /* ASDUs received by type id and cause */
static volatile int last_cot[256];      /* cause of the last ASDU of a type */
static volatile int last_neg[256];      /* its P/N bit */
static volatile int startdt_con = 0;
static volatile int stopdt_con = 0;
static volatile int closed = 0;

static void conn_handler(void* parameter, CS104_Connection connection, CS104_ConnectionEvent event)
{
    (void)parameter;
    (void)connection;
    switch (event) {
    case CS104_CONNECTION_STARTDT_CON_RECEIVED:
        startdt_con = 1;
        SAY("STARTDT_CON");
        break;
    case CS104_CONNECTION_STOPDT_CON_RECEIVED:
        stopdt_con = 1;
        SAY("STOPDT_CON");
        break;
    case CS104_CONNECTION_CLOSED:
        closed = 1;
        SAY("CLOSED");
        break;
    case CS104_CONNECTION_FAILED:
        closed = 1;
        SAY("FAILED");
        break;
    default:
        break;
    }
}

static void time_suffix(CP56Time2a t, char* out, size_t n)
{
    if (t == NULL) {
        out[0] = 0;
        return;
    }
    snprintf(out, n, " time_ms=%llu time_iv=%d time_su=%d", (unsigned long long)CP56Time2a_toMsTimestamp(t),
             CP56Time2a_isInvalid(t) ? 1 : 0, CP56Time2a_isSummerTime(t) ? 1 : 0);
}

static void print_object(TypeID type, InformationObject io)
{
    char t[96] = "";
    int ioa = InformationObject_getObjectAddress(io);
    switch (type) {
    case M_SP_NA_1:
        SAY("OBJ ioa=%d value=%d q=0x%02x", ioa, SinglePointInformation_getValue((SinglePointInformation)io) ? 1 : 0,
            SinglePointInformation_getQuality((SinglePointInformation)io));
        break;
    case M_SP_TB_1:
        time_suffix(SinglePointWithCP56Time2a_getTimestamp((SinglePointWithCP56Time2a)io), t, sizeof t);
        SAY("OBJ ioa=%d value=%d q=0x%02x%s", ioa, SinglePointInformation_getValue((SinglePointInformation)io) ? 1 : 0,
            SinglePointInformation_getQuality((SinglePointInformation)io), t);
        break;
    case M_DP_NA_1:
        SAY("OBJ ioa=%d value=%d q=0x%02x", ioa, (int)DoublePointInformation_getValue((DoublePointInformation)io),
            DoublePointInformation_getQuality((DoublePointInformation)io));
        break;
    case M_DP_TB_1:
        time_suffix(DoublePointWithCP56Time2a_getTimestamp((DoublePointWithCP56Time2a)io), t, sizeof t);
        SAY("OBJ ioa=%d value=%d q=0x%02x%s", ioa, (int)DoublePointInformation_getValue((DoublePointInformation)io),
            DoublePointInformation_getQuality((DoublePointInformation)io), t);
        break;
    case M_ME_NB_1:
        SAY("OBJ ioa=%d value=%d q=0x%02x", ioa, MeasuredValueScaled_getValue((MeasuredValueScaled)io),
            MeasuredValueScaled_getQuality((MeasuredValueScaled)io));
        break;
    case M_ME_TE_1:
        time_suffix(MeasuredValueScaledWithCP56Time2a_getTimestamp((MeasuredValueScaledWithCP56Time2a)io), t, sizeof t);
        SAY("OBJ ioa=%d value=%d q=0x%02x%s", ioa, MeasuredValueScaled_getValue((MeasuredValueScaled)io),
            MeasuredValueScaled_getQuality((MeasuredValueScaled)io), t);
        break;
    case M_ME_NC_1:
        SAY("OBJ ioa=%d value=%.3f q=0x%02x", ioa, MeasuredValueShort_getValue((MeasuredValueShort)io),
            MeasuredValueShort_getQuality((MeasuredValueShort)io));
        break;
    case M_ME_TF_1:
        time_suffix(MeasuredValueShortWithCP56Time2a_getTimestamp((MeasuredValueShortWithCP56Time2a)io), t, sizeof t);
        SAY("OBJ ioa=%d value=%.3f q=0x%02x%s", ioa, MeasuredValueShort_getValue((MeasuredValueShort)io),
            MeasuredValueShort_getQuality((MeasuredValueShort)io), t);
        break;
    case M_IT_NA_1: {
        BinaryCounterReading bcr = IntegratedTotals_getBCR((IntegratedTotals)io);
        SAY("OBJ ioa=%d value=%d q=0x%02x", ioa, BinaryCounterReading_getValue(bcr),
            BinaryCounterReading_isInvalid(bcr) ? 0x80 : 0);
        break;
    }
    default:
        SAY("OBJ ioa=%d", ioa);
        break;
    }
}

static bool asdu_handler(void* parameter, int address, CS101_ASDU asdu)
{
    (void)parameter;
    (void)address;
    TypeID type = CS101_ASDU_getTypeID(asdu);
    int cot = (int)CS101_ASDU_getCOT(asdu);
    int neg = CS101_ASDU_isNegative(asdu) ? 1 : 0;
    int n = CS101_ASDU_getNumberOfElements(asdu);
    SAY("ASDU type=%d cot=%d ca=%d oa=%d neg=%d test=%d n=%d", (int)type, cot, CS101_ASDU_getCA(asdu),
        CS101_ASDU_getOA(asdu), neg, CS101_ASDU_isTest(asdu) ? 1 : 0, n);
    switch (type) {
    case M_SP_NA_1:
    case M_SP_TB_1:
    case M_DP_NA_1:
    case M_DP_TB_1:
    case M_ME_NB_1:
    case M_ME_TE_1:
    case M_ME_NC_1:
    case M_ME_TF_1:
    case M_IT_NA_1:
        for (int i = 0; i < n; i++) {
            InformationObject io = CS101_ASDU_getElement(asdu, i);
            if (io != NULL) {
                print_object(type, io);
                InformationObject_destroy(io);
            }
        }
        break;
    default:
        break;
    }
    if ((int)type >= 0 && (int)type < 256) {
        last_cot[(int)type] = cot;
        last_neg[(int)type] = neg;
        if (cot >= 0 && cot < 64)
            count[(int)type][cot]++;
    }
    return true;
}

/* Wait until an ASDU of this type and cause has arrived more often than `before`. */
static bool wait_for(int type, int cot, int before, int ms)
{
    for (int waited = 0; waited < ms; waited += 20) {
        if (count[type][cot] > before)
            return true;
        if (closed)
            return false;
        Thread_sleep(20);
    }
    return count[type][cot] > before;
}

static void command(CS104_Connection con, const char* name, int type, InformationObject io, int ca)
{
    int before = 0;
    for (int c = 0; c < 64; c++)
        before += count[type][c];
    bool sent = CS104_Connection_sendProcessCommandEx(con, CS101_COT_ACTIVATION, ca, io);
    InformationObject_destroy(io);
    bool answered = false;
    for (int waited = 0; waited < 3000 && !answered; waited += 20) {
        int now = 0;
        for (int c = 0; c < 64; c++)
            now += count[type][c];
        answered = now > before;
        if (!answered)
            Thread_sleep(20);
    }
    SAY("CMD %s type=%d sent=%d answered=%d cot=%d neg=%d", name, type, sent ? 1 : 0, answered ? 1 : 0,
        answered ? last_cot[type] : -1, answered ? last_neg[type] : -1);
}

static volatile int second_started = 0;
static volatile int second_done = 0;

static void second_handler(void* parameter, CS104_Connection connection, CS104_ConnectionEvent event)
{
    (void)parameter;
    (void)connection;
    if (event == CS104_CONNECTION_STARTDT_CON_RECEIVED) {
        second_started = 1;
        SAY("SECOND STARTDT_CON");
    }
    else if (event == CS104_CONNECTION_CLOSED || event == CS104_CONNECTION_FAILED)
        SAY("SECOND CLOSED");
}

static bool second_asdu(void* parameter, int address, CS101_ASDU asdu)
{
    (void)parameter;
    (void)address;
    int type = CS101_ASDU_getTypeID(asdu), cot = CS101_ASDU_getCOT(asdu);
    SAY("SECOND ASDU type=%d cot=%d", type, cot);
    if (type == C_IC_NA_1 && cot == CS101_COT_ACTIVATION_TERMINATION)
        second_done = 1;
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
    if (argc < 5) {
        fprintf(stderr, "usage: %s <host> <port> <ca> <wait ms> [tls <authority> <certificate> <key> <12|13>]\n", argv[0]);
        return 2;
    }
    const char* host = argv[1];
    int port = atoi(argv[2]);
    int ca = atoi(argv[3]);
    int wait_ms = atoi(argv[4]);

    bool tls = argc == 10;
    CS104_Connection con = tls ? CS104_Connection_createSecure(host, port, tls_files(argv + 6)) : CS104_Connection_create(host, port);
    CS104_Connection_setConnectTimeout(con, 5000);
    CS104_Connection_setConnectionHandler(con, conn_handler, NULL);
    CS104_Connection_setASDUReceivedHandler(con, asdu_handler, NULL);
    if (!CS104_Connection_connect(con)) {
        SAY("CONNECT_FAILED");
        CS104_Connection_destroy(con);
        return 1;
    }
    CS104_Connection_sendStartDT(con);
    for (int waited = 0; waited < 5000 && !startdt_con; waited += 20)
        Thread_sleep(20);
    if (!startdt_con) {
        SAY("NO_STARTDT_CON");
        CS104_Connection_destroy(con);
        return 1;
    }

    int before = count[C_IC_NA_1][CS101_COT_ACTIVATION_TERMINATION];
    CS104_Connection_sendInterrogationCommand(con, CS101_COT_ACTIVATION, ca, IEC60870_QOI_STATION);
    wait_for(C_IC_NA_1, CS101_COT_ACTIVATION_TERMINATION, before, 5000);
    SAY("GI_DONE");

    before = count[C_CI_NA_1][CS101_COT_ACTIVATION_TERMINATION];
    CS104_Connection_sendCounterInterrogationCommand(con, CS101_COT_ACTIVATION, ca,
                                                     IEC60870_QCC_RQT_GENERAL | IEC60870_QCC_FRZ_READ);
    wait_for(C_CI_NA_1, CS101_COT_ACTIVATION_TERMINATION, before, 5000);
    SAY("CI_DONE");

    before = count[M_SP_NA_1][CS101_COT_REQUEST];
    CS104_Connection_sendReadCommand(con, ca, 2001);
    wait_for(M_SP_NA_1, CS101_COT_REQUEST, before, 3000);
    SAY("READ_DONE");

    command(con, "C_SC_NA_1", C_SC_NA_1, (InformationObject)SingleCommand_create(NULL, 5000, true, false, 0), ca);
    command(con, "C_SC_NA_1_select", C_SC_NA_1, (InformationObject)SingleCommand_create(NULL, 5000, true, true, 0), ca);
    command(con, "C_DC_NA_1", C_DC_NA_1, (InformationObject)DoubleCommand_create(NULL, 5001, 2, false, 0), ca);
    command(con, "C_RC_NA_1", C_RC_NA_1, (InformationObject)StepCommand_create(NULL, 5002, IEC60870_STEP_HIGHER, false, 0), ca);
    command(con, "C_SE_NA_1", C_SE_NA_1, (InformationObject)SetpointCommandNormalized_create(NULL, 5003, 0.5f, false, 0), ca);
    command(con, "C_SE_NB_1", C_SE_NB_1, (InformationObject)SetpointCommandScaled_create(NULL, 5004, 1000, false, 0), ca);
    command(con, "C_SE_NC_1", C_SE_NC_1, (InformationObject)SetpointCommandShort_create(NULL, 5005, 1.5f, false, 0), ca);
    command(con, "C_BO_NA_1", C_BO_NA_1, (InformationObject)Bitstring32Command_create(NULL, 5006, 0x12345678), ca);
    struct sCP56Time2a now;
    CP56Time2a_createFromMsTimestamp(&now, Hal_getTimeInMs());
    command(con, "C_CS_NA_1", C_CS_NA_1, (InformationObject)ClockSynchronizationCommand_create(NULL, 0, &now), ca);
    command(con, "C_RP_NA_1", C_RP_NA_1, (InformationObject)ResetProcessCommand_create(NULL, 0, IEC60870_QRP_GENERAL_RESET), ca);
    SAY("COMMANDS_DONE");

    for (int waited = 0; waited < wait_ms && !closed; waited += 20)
        Thread_sleep(20);

    CS104_Connection two = tls ? CS104_Connection_createSecure(host, port, tls_files(argv + 6)) : CS104_Connection_create(host, port);
    CS104_Connection_setConnectTimeout(two, 5000);
    CS104_Connection_setConnectionHandler(two, second_handler, NULL);
    CS104_Connection_setASDUReceivedHandler(two, second_asdu, NULL);
    if (CS104_Connection_connect(two)) {
        CS104_Connection_sendStartDT(two);
        for (int waited = 0; waited < 5000 && !second_started; waited += 20)
            Thread_sleep(20);
        CS104_Connection_sendInterrogationCommand(two, CS101_COT_ACTIVATION, ca, IEC60870_QOI_STATION);
        for (int waited = 0; waited < 5000 && !second_done; waited += 20)
            Thread_sleep(20);
        SAY("SECOND_DONE first_closed=%d", closed);
        /* the test changes a value now */
        Thread_sleep(1500);
    }
    CS104_Connection_destroy(two);

    CS104_Connection_sendStopDT(con);
    for (int waited = 0; waited < 3000 && !stopdt_con && !closed; waited += 20)
        Thread_sleep(20);
    CS104_Connection_destroy(con);
    SAY("DONE");
    return 0;
}
