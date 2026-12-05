package com.digitalpals.fusebox

import com.digitalpals.fusebox.data.FuseboxJson
import com.digitalpals.fusebox.data.RedeemBody
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** The server's `banked_resets::Action` requires `action` and `confirmed`; the app must send them. */
class RedeemBodyTest {
    @Test
    fun redeemBodySendsEveryFieldTheServerRequires() {
        val raw = FuseboxJson.encodeToString(RedeemBody.serializer(), RedeemBody.redeem("request-1", "grant-1"))
        val body: JsonObject = FuseboxJson.parseToJsonElement(raw).jsonObject
        assertEquals("redeem", body["action"]?.jsonPrimitive?.content)
        assertEquals("request-1", body["request_id"]?.jsonPrimitive?.content)
        assertEquals("grant-1", body["grant_id"]?.jsonPrimitive?.content)
        assertTrue(body["confirmed"]?.jsonPrimitive?.boolean == true)
    }
}
