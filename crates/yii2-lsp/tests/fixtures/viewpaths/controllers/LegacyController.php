<?php

namespace app\controllers;

use yii\web\Controller;

class LegacyController extends Controller
{
    public function init()
    {
        parent::init();
        if (YII_ENV_DEV) {
            $this->setViewPath('@app/views/themes/dark/legacy');
        }
    }

    public function actionList()
    {
        return $this->render('list');
    }
}
