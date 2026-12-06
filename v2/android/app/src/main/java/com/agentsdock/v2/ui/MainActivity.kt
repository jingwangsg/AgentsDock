package com.agentsdock.v2.ui

import android.content.Intent
import android.os.Bundle
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import com.agentsdock.v2.core.AgentsDockRepository
import com.agentsdock.v2.core.AndroidKeystoreTokenStore
import com.agentsdock.v2.core.NativeBridge
import java.io.File

class MainActivity : ComponentActivity() {
    private lateinit var repository: AgentsDockRepository

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val dbFile = File(filesDir, "agentsdock_v2.sqlite3")
        val tokenStore = AndroidKeystoreTokenStore(applicationContext)
        repository = AgentsDockRepository(dbFile.absolutePath, tokenStore = tokenStore)
        Log.i(TAG, "Loaded AgentsDock v2 native core (${NativeBridge.nativeVersion()})")
        handlePairingIntent(intent)
        repository.syncNow()

        setContent {
            AgentsDockRootScreen(repo = repository)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        if (::repository.isInitialized) {
            handlePairingIntent(intent)
        }
    }

    override fun onResume() {
        super.onResume()
        if (::repository.isInitialized) {
            repository.setForeground(true)
        }
    }

    override fun onPause() {
        super.onPause()
        if (::repository.isInitialized) {
            repository.setForeground(false)
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        if (::repository.isInitialized) {
            repository.close()
        }
    }

    private fun handlePairingIntent(intent: Intent?) {
        val dataStr = intent?.dataString ?: return
        if (dataStr.startsWith("agentsdock://", ignoreCase = true)) {
            val ok = repository.importPairingUrl(dataStr)
            Log.i(TAG, "Imported pairing deep link: ok=$ok")
        }
    }

    companion object {
        private const val TAG = "AgentsDockV2"
    }
}
