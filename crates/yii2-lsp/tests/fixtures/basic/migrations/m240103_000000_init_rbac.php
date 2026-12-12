<?php

use yii\db\Migration;

class m240103_000000_init_rbac extends Migration
{
    public function up()
    {
        $auth = Yii::$app->authManager;
        $admin = $auth->createRole('admin');
        $auth->add($admin);
        $update = $auth->createPermission('updatePost');
        $auth->add($update);
        $auth->addChild($admin, $update);
    }
}
