<?php

namespace app\controllers;

use yii\web\Controller;

class RuntimeController extends Controller
{
    public function getViewPath()
    {
        return $this->module->getBasePath() . '/' . $this->fetchFolderFromDatabase();
    }

    public function actionShow()
    {
        return $this->render('nothing-to-see');
    }
}
